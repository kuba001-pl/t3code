//! The model picker (`ModelPickerContent.tsx`, `ModelPickerSidebar.tsx`, `ModelListRow.tsx`,
//! `ComposerModelEffort.tsx`): the providers, their models, the picked model's options and a
//! footer with the speed and the permissions.

use std::collections::HashSet;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::Input;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, FocusHandle, Focusable as _, FontWeight, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Window, deferred, div, px,
};
use t3_client::t3_protocol::common::{ModelSelection, OptionValue};
use t3_client::t3_protocol::config::{ProviderStatus, ServerProvider, ServerProviderModel};

use super::traits::{self, Kind, Trait, Ultrathink};
use super::{Composer, FAVORITES_TAB, rail_indicator};
use crate::i18n::{counted, meaning, t};
use crate::mentions::{ModelCandidate, score_model};
use crate::menu;
use crate::prefs::dp;
use crate::session::{Machine, OpenSettings, Session};
use crate::settings::widgets::{kbd, switch, tabbed};
use crate::theme::{Theme, radius};
use crate::toast::Toast;
use crate::ui::{Badge, Tipped, account_icon, icon};

/// The key context `modelPickerOpen` stands for.
pub const CONTEXT: &str = "ModelPicker";
/// The settings' Providers page with its "Add provider" dialog.
pub const ADD_PROVIDER: &str = "/settings/providers?add=1";
/// `MODEL_PICKER_JUMP_KEYBINDING_COMMANDS`.
const JUMPS: usize = 9;

pub(super) struct Picker {
    /// The row the keyboard or the pointer is on, by its key.
    highlighted: Option<String>,
    /// The unfolded groups of older models and of backends.
    expanded: HashSet<String>,
    scroll: ScrollHandle,
    rail: FocusHandle,
    rail_at: usize,
    column: FocusHandle,
    column_at: usize,
    /// The option whose menu is open beside the column.
    menu: Option<String>,
}

impl Picker {
    pub fn new(cx: &mut App) -> Self {
        Self {
            highlighted: None,
            expanded: HashSet::new(),
            scroll: ScrollHandle::new(),
            rail: cx.focus_handle().tab_stop(true),
            rail_at: 0,
            column: cx.focus_handle().tab_stop(true),
            column_at: 0,
            menu: None,
        }
    }
}

struct Row<'a> {
    key: String,
    line: Line<'a>,
}

enum Line<'a> {
    Model(&'a ServerProvider, &'a ServerProviderModel),
    /// Unfolds the older models above it.
    Older {
        open: bool,
    },
    /// A backend of a provider that has several (`subProviders`).
    Backend {
        name: &'a str,
        unusable: Option<&'a str>,
        models: usize,
        open: bool,
    },
}

/// A row of the column beside the models.
enum Cell<'a> {
    Level {
        option: &'a Trait,
        value: OptionValue,
        label: String,
        description: Option<&'a str>,
        picked: bool,
        is_default: bool,
    },
    Switch(&'a Trait),
    Menu(&'a Trait),
}

fn flag(model: &ServerProviderModel, name: &str) -> bool {
    model.extra.get(name).and_then(serde_json::Value::as_bool) == Some(true)
}

fn backend(model: &ServerProviderModel) -> Option<&str> {
    model.extra.get("subProvider")?.as_str()
}

fn model_key(provider: &str, model: &str) -> String {
    format!("model:{provider}:{model}")
}

fn older_key(provider: &str) -> String {
    format!("legacy-models:{provider}")
}

fn backend_key(provider: &str, name: &str) -> String {
    format!("sub-provider:{provider}:{name}")
}

fn available(provider: &ServerProvider) -> bool {
    provider.enabled && provider.availability.as_deref() != Some("unavailable")
}

/// `isProviderInstancePickerReady`.
fn ready(provider: &ServerProvider) -> bool {
    if !available(provider) {
        return false;
    }
    let backends = (provider.extra.get("subProviders")).and_then(|backends| backends.as_array());
    match (provider.status, backends) {
        (ProviderStatus::Ready, _) => true,
        (ProviderStatus::Warning, Some(backends)) => provider.models.iter().any(|model| {
            let mut backends = backends.iter();
            backend(model).is_some_and(|name| {
                backends.any(|backend| {
                    backend["name"] == name && backend["unavailableReason"].is_null()
                })
            })
        }),
        (_, Some(_)) => false,
        _ if provider
            .extra
            .get("modelsRetained")
            .is_some_and(|kept| *kept == true) =>
        {
            true
        }
        (ProviderStatus::Warning, None) => {
            provider.installed
                && provider.auth.status == "authenticated"
                && !provider.models.is_empty()
        }
        _ => false,
    }
}

/// `hasProviderSetup`.
fn has_setup(provider: &ServerProvider) -> bool {
    let setup = provider.extra.get("setup");
    let offers = |name: &str| setup.is_some_and(|setup| setup[name] == true);
    provider.driver == "antigravity" || offers("canAuthenticate") || offers("canInstall")
}

pub fn provider_name(provider: &ServerProvider) -> String {
    let name = provider.display_name.as_deref().map(str::trim);
    name.filter(|name| !name.is_empty())
        .unwrap_or(&provider.driver)
        .to_owned()
}

/// `getProviderStatusMessage`.
fn status_message(provider: &ServerProvider) -> String {
    let name = provider_name(provider);
    let advisory = provider.extra.get("compatibilityAdvisory");
    let signed_out = provider.auth.status == "unauthenticated";
    let broken = advisory
        .filter(|advisory| !signed_out && advisory["status"] == "broken")
        .and_then(|advisory| advisory["message"].as_str());
    if let Some(message) = broken.or(provider.message.as_deref()) {
        return message.to_owned();
    }
    if !provider.installed && has_setup(provider) {
        return tr!(
            "Open provider setup to install {provider} on this environment.",
            provider = name
        );
    }
    if signed_out {
        return match provider.driver.as_str() {
            "antigravity" => t("Open provider setup to sign in with Google."),
            _ if has_setup(provider) => t("Open provider setup to sign in."),
            _ => t("Sign in via the CLI to authenticate again."),
        }
        .to_owned();
    }
    match provider.status {
        ProviderStatus::Error => tr!("{providerName} provider is unavailable.", name),
        ProviderStatus::Ready => t("No models are available for this provider.").to_owned(),
        _ => tr!("{providerName} provider has limited availability.", name),
    }
}

/// `describeUnavailableInstance`.
fn describe(provider: &ServerProvider) -> String {
    let label = provider_name(provider);
    if !provider.enabled && available(provider) || provider.status == ProviderStatus::Disabled {
        return tr!("{label}: Disabled in settings.", label);
    }
    if provider.status == ProviderStatus::Ready && available(provider) {
        return label;
    }
    let message = provider.message.as_deref().map(str::trim);
    match (message.filter(|text| !text.is_empty()), provider.status) {
        (Some(message), ProviderStatus::Error) => {
            tr!("{label}: Unavailable. {message}", label, message)
        }
        (Some(message), ProviderStatus::Warning) => {
            tr!("{label}: Limited. {message}", label, message)
        }
        (Some(message), _) => tr!("{label}: Not ready. {message}", label, message),
        (None, ProviderStatus::Error) => tr!("{label}: Unavailable.", label),
        (None, ProviderStatus::Warning) => tr!("{label}: Limited.", label),
        (None, _) => tr!("{label}: Not ready.", label),
    }
}

impl Machine {
    /// `getAppModelOptionsForInstance`: the models the settings offer, in the order they give.
    /// `kept` stays although it is hidden: hiding only concerns new choices.
    pub fn offered_models<'a>(
        &self,
        provider: &'a ServerProvider,
        kept: Option<&str>,
    ) -> Vec<&'a ServerProviderModel> {
        let settings = &self.server_settings["providerModelPreferences"][&provider.instance_id];
        let listed = |name: &str| -> Vec<&str> {
            let values = settings[name].as_array().into_iter().flatten();
            values.filter_map(|value| value.as_str()).collect()
        };
        let (hidden, order) = (listed("hiddenModels"), listed("modelOrder"));
        let mut models: Vec<_> = (provider.models.iter())
            .filter(|model| {
                let hidden = !model.is_custom && hidden.contains(&model.slug.as_str());
                (!hidden || kept == Some(model.slug.as_str()))
                    && !(provider.driver == "antigravity" && model.slug == "antigravity-default")
            })
            .collect();
        models.sort_by_key(|model| {
            let place = order.iter().position(|slug| *slug == model.slug);
            (place.unwrap_or(usize::MAX), model.is_custom)
        });
        models
    }
}

impl Composer {
    /// Closes the picker for a menu that takes the focus from it.
    pub fn leave_picker(&mut self, cx: &mut Context<Self>) {
        self.picker_open = false;
        self.picker.menu = None;
        self.close_permissions(cx);
        cx.notify();
    }

    /// Opening focuses the model search, as the web does; closing gives focus back to the editor.
    pub fn set_picker_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_open = open;
        self.picker.menu = None;
        self.close_permissions(cx);
        if !open {
            self.focus(window, cx);
            cx.notify();
            return;
        }
        self.picker_search.update(cx, |search, cx| {
            search.set_value("", window, cx);
            search.focus(window, cx);
        });
        // Opens on Favorites when one of them can be picked, like the web.
        let session = self.session.read(cx);
        let current = self.effective_model(cx);
        let pickable = session.favorites.iter().any(|(provider, model)| {
            let mut providers = session.project_providers(cx);
            providers
                .find(|usable| usable.instance_id == *provider && ready(usable))
                .is_some_and(|usable| {
                    let models = session.offered_models(usable, None);
                    models.iter().any(|option| option.slug == *model)
                })
        });
        // The groups that hold the picked model start unfolded.
        let mut expanded = HashSet::new();
        if let Some(current) = &current
            && let Some((provider, model)) = Self::catalog(session, current)
        {
            let id = &provider.instance_id;
            if flag(model, "isLegacy") && !session.is_favorite(id, &model.slug) {
                expanded.insert(older_key(id));
            }
            expanded.extend(backend(model).map(|name| backend_key(id, name)));
        }
        self.picker_provider = if pickable {
            Some(FAVORITES_TAB.to_owned())
        } else {
            current.as_ref().map(|model| model.instance_id.clone())
        };
        self.picker.expanded = expanded;
        self.highlight_first(cx);
        // The server looks for newly released models (`refreshModelCatalog`).
        self.session.update(cx, Session::refresh_model_catalog);
        cx.notify();
    }

    /// `autoHighlight`: the picked model's row, else the first.
    fn highlight_first(&mut self, cx: &App) {
        let session = self.session.read(cx);
        let rows = self.picker_rows(session, cx);
        let current = self
            .effective_model(cx)
            .map(|model| model_key(&model.instance_id, &model.model));
        let searching = !self.picker_search.read(cx).value().trim().is_empty();
        let at = (!searching)
            .then(|| {
                rows.iter()
                    .position(|row| Some(&row.key) == current.as_ref())
            })
            .flatten()
            .or_else(|| rows.iter().position(Row::can_pick));
        let key = at.map(|at| rows[at].key.clone());
        self.picker.highlighted = key;
        self.picker.scroll.scroll_to_item(at.unwrap_or(0));
    }

    pub(super) fn picker_typed(&mut self, cx: &mut Context<Self>) {
        self.highlight_first(cx);
        cx.notify();
    }

    fn tab(&self, cx: &App) -> Option<String> {
        self.picker_provider.clone().or_else(|| {
            self.effective_model(cx)
                .map(|model| model.instance_id.clone())
        })
    }

    /// The rows on screen: `filteredModels` in the groups its provider has.
    fn picker_rows<'a>(&self, session: &'a Session, cx: &App) -> Vec<Row<'a>> {
        let current = self.effective_model(cx);
        let models = |provider: &'a ServerProvider| {
            let kept = (current.as_ref())
                .filter(|current| {
                    current.instance_id == provider.instance_id
                        && matches!(session.selection, crate::session::Selection::Thread(_))
                })
                .map(|current| current.model.as_str());
            let models = session.offered_models(provider, kept);
            models.into_iter().map(move |model| (provider, model))
        };
        let row = |(provider, model): (&'a ServerProvider, &'a ServerProviderModel)| Row {
            key: model_key(&provider.instance_id, &model.slug),
            line: Line::Model(provider, model),
        };
        let starred = |(provider, model): &(&ServerProvider, &ServerProviderModel)| {
            session.is_favorite(&provider.instance_id, &model.slug)
        };
        let usable = || {
            session
                .project_providers(cx)
                .filter(|provider| ready(provider))
        };
        let query = self.picker_search.read(cx).value().trim().to_lowercase();
        if !query.is_empty() {
            let mut found: Vec<_> = usable()
                .flat_map(models)
                .filter_map(|(provider, model)| {
                    let candidate = ModelCandidate {
                        instance_id: provider.instance_id.clone(),
                        slug: model.slug.clone(),
                        name: model.name.clone(),
                        short_name: model.short_name.clone(),
                        sub_provider: backend(model).map(str::to_owned),
                        driver: provider.driver.clone(),
                        provider_name: provider_name(provider),
                    };
                    let starred = starred(&(provider, model));
                    let score = score_model(&candidate, &query)?;
                    // `MODEL_PICKER_FAVORITE_SCORE_BOOST`; an exact name comes first anyway.
                    let boost = if starred && score > -1000 { 24 } else { 0 };
                    Some((score - boost, !starred, (provider, model)))
                })
                .collect();
            found.sort_by_key(|(score, plain, _)| (*score, *plain));
            return found.into_iter().map(|(_, _, found)| row(found)).collect();
        }
        let tab = self.tab(cx);
        if tab.as_deref() == Some(FAVORITES_TAB) {
            return usable().flat_map(models).filter(starred).map(row).collect();
        }
        let Some(provider) = usable().find(|provider| Some(&provider.instance_id) == tab.as_ref())
        else {
            return Vec::new();
        };
        let id = &provider.instance_id;
        let mut own: Vec<_> = models(provider).collect();
        own.sort_by_key(|model| !starred(model));
        let backends = provider.extra.get("subProviders");
        let backends = backends.and_then(|backends| backends.as_array());
        if let Some(backends) = backends.filter(|backends| !backends.is_empty()) {
            let named = |name: &str| backends.iter().any(|backend| backend["name"] == name);
            let (grouped, loose): (Vec<_>, Vec<_>) = own
                .into_iter()
                .partition(|(_, model)| backend(model).is_some_and(named));
            let mut rows: Vec<Row> = loose.into_iter().map(row).collect();
            for group in backends {
                let Some(name) = group["name"].as_str() else {
                    continue;
                };
                let of_group = |model: &&(&ServerProvider, &ServerProviderModel)| {
                    backend(model.1) == Some(name)
                };
                let key = backend_key(id, name);
                let open = self.picker.expanded.contains(&key);
                rows.push(Row {
                    key,
                    line: Line::Backend {
                        name,
                        unusable: group["unavailableReason"].as_str(),
                        models: grouped.iter().filter(of_group).count(),
                        open,
                    },
                });
                if open {
                    rows.extend(grouped.iter().filter(of_group).copied().map(row));
                }
            }
            return rows;
        }
        let (older, newer): (Vec<_>, Vec<_>) = own
            .into_iter()
            .partition(|model| flag(model.1, "isLegacy") && !starred(model));
        let mut rows: Vec<Row> = newer.into_iter().map(row).collect();
        if !older.is_empty() {
            let key = older_key(id);
            let open = self.picker.expanded.contains(&key);
            if open {
                rows.extend(older.into_iter().map(row));
            }
            rows.push(Row {
                key,
                line: Line::Older { open },
            });
        }
        rows
    }

    /// The rail's tabs under Favorites, and whether each can be opened.
    fn rail_tabs<'a>(&self, session: &'a Session, cx: &App) -> Vec<(&'a ServerProvider, bool)> {
        session
            .project_providers(cx)
            .map(|provider| (provider, ready(provider) || offers_setup(provider)))
            .collect()
    }

    fn open_tab(&mut self, tab: String, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_provider = Some(tab);
        self.picker_search
            .update(cx, |search, cx| search.focus(window, cx));
        self.highlight_first(cx);
        cx.notify();
    }

    /// `adjacentModelPickerProvider`.
    fn step_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let tabs: Vec<String> = std::iter::once(FAVORITES_TAB.to_owned())
            .chain(
                self.rail_tabs(session, cx)
                    .into_iter()
                    .filter(|(_, opens)| *opens)
                    .map(|(provider, _)| provider.instance_id.clone()),
            )
            .collect();
        let at = tabs
            .iter()
            .position(|tab| Some(tab) == self.tab(cx).as_ref());
        let next = match (at, forward) {
            (None, true) => 0,
            (None, false) => tabs.len() - 1,
            (Some(at), true) => (at + 1) % tabs.len(),
            (Some(at), false) => (at + tabs.len() - 1) % tabs.len(),
        };
        self.picker_search
            .update(cx, |search, cx| search.set_value("", window, cx));
        self.open_tab(tabs[next].clone(), window, cx);
    }

    /// `modelPicker.previousProvider`, `modelPicker.nextProvider` and the jumps.
    pub(super) fn picker_command(
        &mut self,
        command: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.picker_open {
            return;
        }
        match command {
            "previousProvider" => self.step_tab(false, window, cx),
            "nextProvider" => self.step_tab(true, window, cx),
            _ => {
                let jump = command.strip_prefix("jump.");
                let Some(jump) = jump.and_then(|number| number.parse::<usize>().ok()) else {
                    return;
                };
                let session = self.session.read(cx);
                let rows = self.picker_rows(session, cx);
                let mut models = rows
                    .iter()
                    .filter(|row| matches!(row.line, Line::Model(..)));
                let key = models
                    .nth(jump.saturating_sub(1))
                    .map(|row| row.key.clone());
                if let Some(key) = key {
                    self.pick_row(&key, window, cx);
                }
            }
        }
    }

    /// A model's row picks it and leads on to its levels; a group's row folds it.
    fn pick_row(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let rows = self.picker_rows(session, cx);
        let Some(row) = rows.iter().find(|row| row.key == key) else {
            return;
        };
        if !row.can_pick() {
            return;
        }
        let Line::Model(provider, model) = row.line else {
            if !self.picker.expanded.remove(key) {
                self.picker.expanded.insert(key.to_owned());
            }
            self.picker.highlighted = Some(key.to_owned());
            cx.notify();
            return;
        };
        let pick = (provider.instance_id.clone(), model.slug.clone());
        self.picker.highlighted = Some(key.to_owned());
        self.switch_model(&pick.0, &pick.1, cx);
        self.focus_column(false, window, cx);
    }

    /// `onProviderModelSelect`: the options last used with a model come back with it.
    pub(super) fn switch_model(&mut self, provider: &str, model: &str, cx: &mut Context<Self>) {
        let shown = self.effective_model(cx);
        if shown.is_some_and(|shown| shown.instance_id == provider && shown.model == model) {
            return;
        }
        if self.session.read(cx).keeps_provider(provider, cx) {
            let title = t("Start a new chat to switch providers");
            let detail =
                t("This thread does not support switching providers after it has started.");
            let toast = Toast::new(crate::toast::Kind::Warning, title).description(detail);
            crate::toast::show(toast, cx);
            return;
        }
        let selection = self.session.update(cx, |session, cx| {
            session.with_last_options(provider, model, cx)
        });
        self.select_model(selection, cx);
    }

    /// `focusEffort`: the picked level, else the first; with `any`, whatever stands first.
    fn focus_column(&mut self, any: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let options = self.picked_traits(cx);
        let cells = self.cells(&options, cx);
        let level = |cell: &Cell| matches!(cell, Cell::Level { .. });
        let locked = self.levels_locked(&options, cx);
        let at = (!locked)
            .then(|| {
                let picked = |cell: &Cell| matches!(cell, Cell::Level { picked: true, .. });
                (cells.iter().position(picked)).or_else(|| cells.iter().position(level))
            })
            .flatten()
            .or_else(|| {
                any.then(|| cells.iter().position(|cell| !level(cell)))
                    .flatten()
            });
        let Some(at) = at else {
            return false;
        };
        self.picker.column_at = at;
        let column = self.picker.column.clone();
        window.focus(&column, cx);
        cx.notify();
        true
    }

    /// `composer.effort` with the picker open or just opened.
    pub(super) fn show_effort(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.picker_open {
            self.set_picker_open(true, window, cx);
        }
        self.focus_column(true, window, cx);
    }

    fn picked_traits(&self, cx: &App) -> Vec<Trait> {
        let Some(selection) = self.effective_model(cx) else {
            return Vec::new();
        };
        let model = Self::catalog(self.session.read(cx), &selection).map(|(_, model)| model);
        model.map_or_else(Vec::new, |model| {
            traits::of(model, selection.options.as_deref())
        })
    }

    fn prompt_ultrathink(&self, cx: &App) -> Ultrathink {
        Ultrathink::of(&self.input.read(cx).value())
    }

    /// An "ultrathink" the user wrote decides the level; the column then only says so.
    fn levels_locked(&self, options: &[Trait], cx: &App) -> bool {
        let prompt = self.prompt_ultrathink(cx);
        prompt == Ultrathink::Body
            && (traits::layout(options).effort)
                .is_some_and(|effort| traits::by_prompt(options, effort, prompt))
    }

    fn cells<'a>(&self, options: &'a [Trait], cx: &App) -> Vec<Cell<'a>> {
        let parts = traits::layout(options);
        let prompt = self.prompt_ultrathink(cx);
        let mut cells = Vec::new();
        match parts.effort.map(|option| (option, &option.kind)) {
            Some((option, Kind::Boolean(on))) => {
                cells.extend([true, false].map(|value| Cell::Level {
                    option,
                    value: OptionValue::Bool(value),
                    label: traits::state(value).to_owned(),
                    description: None,
                    picked: (*on == Some(true)) == value,
                    is_default: false,
                }));
            }
            Some((option, Kind::Select { .. })) => {
                let by_prompt = traits::by_prompt(options, option, prompt);
                let shown = option.shown().filter(|_| !by_prompt);
                cells.extend(option.offered().map(|choice| Cell::Level {
                    option,
                    value: OptionValue::String(choice.id.clone()),
                    label: choice.label.clone(),
                    description: choice.description.as_deref(),
                    picked: shown == Some(choice.id.as_str()),
                    is_default: choice.is_default,
                }));
            }
            None => {}
        }
        cells.extend(parts.others.iter().map(|option| match option.kind {
            Kind::Boolean(_) => Cell::Switch(option),
            Kind::Select { .. } => Cell::Menu(option),
        }));
        cells
    }

    /// `changeSelect` and `changeBoolean`: saves every option with this one changed.
    pub(super) fn set_option(
        &mut self,
        id: &str,
        value: &OptionValue,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let options = self.picked_traits(cx);
        let Some(option) = options.iter().find(|option| option.id == id) else {
            return;
        };
        let prompt = self.prompt_ultrathink(cx);
        if traits::by_prompt(&options, option, prompt) {
            if prompt == Ultrathink::Body {
                return;
            }
            let text = self.input.read(cx).value().to_string();
            if let Some(rest) = traits::without_prefix(&text) {
                self.set_text(rest, window, cx);
            }
        }
        let Some(mut model) = self.effective_model(cx) else {
            return;
        };
        model.options = Some(traits::selections(&options, id, value));
        self.select_model(model, cx);
    }

    /// `composer.increaseEffort` and `composer.decreaseEffort`, going around at the ends.
    pub(super) fn step_effort(&mut self, up: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.is_some() || self.pending_question(cx).is_some() {
            return;
        }
        let options = self.picked_traits(cx);
        let prompt = self.prompt_ultrathink(cx);
        let mut selects = options.iter();
        let Some(option) = selects
            .find(|option| option.reasoning && matches!(option.kind, Kind::Select { .. }))
            .filter(|_| prompt != Ultrathink::Body)
        else {
            return;
        };
        let Kind::Select {
            choices, injected, ..
        } = &option.kind
        else {
            return;
        };
        // Through all of them, so a typed Ultrathink keeps its place, to one that can be picked.
        let current = if traits::by_prompt(&options, option, prompt) {
            Some(traits::ULTRATHINK)
        } else {
            option.shown()
        };
        let count = choices.len();
        let at = |id: Option<&str>| {
            choices
                .iter()
                .position(|choice| Some(choice.id.as_str()) == id)
        };
        let start = at(current).or_else(|| at(option.shown()));
        let next = (1..=count)
            .map(|step| match (start, up) {
                (Some(at), true) => (at + step) % count,
                (Some(at), false) => (at + count - step) % count,
                (None, true) => step - 1,
                (None, false) => count - step,
            })
            .find(|at| !injected.contains(&choices[*at].id) && Some(*at) != start);
        if let Some(next) = next.filter(|_| option.offered().count() > 1) {
            let (id, value) = (option.id.clone(), choices[next].id.clone());
            self.set_option(&id, &OptionValue::String(value), window, cx);
        }
    }

    fn press_cell(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let options = self.picked_traits(cx);
        let locked = self.levels_locked(&options, cx);
        let cells = self.cells(&options, cx);
        let change = match cells.get(at) {
            Some(Cell::Level { option, value, .. }) if !locked => {
                Some((option.id.clone(), value.clone()))
            }
            Some(Cell::Switch(option)) => {
                let on = matches!(option.kind, Kind::Boolean(Some(true)));
                Some((option.id.clone(), OptionValue::Bool(!on)))
            }
            Some(Cell::Menu(option)) => {
                let open = self.picker.menu.as_ref() == Some(&option.id);
                self.picker.menu = (!open).then(|| option.id.clone());
                None
            }
            _ => None,
        };
        self.picker.column_at = at;
        if let Some((id, value)) = change {
            self.set_option(&id, &value, window, cx);
        }
        cx.notify();
    }

    fn picker_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keys = &event.keystroke;
        let plain = !keys.modifiers.modified();
        let handled = match keys.key.as_str() {
            _ if self.picker.menu.is_some() || self.picker_permissions.read(cx).open => {
                return;
            }
            "escape" if plain => {
                self.set_picker_open(false, window, cx);
                true
            }
            "tab" => {
                if keys.modifiers.shift {
                    window.focus_prev(cx);
                } else {
                    window.focus_next(cx);
                }
                true
            }
            _ if self.picker.rail.is_focused(window) => {
                plain && self.rail_key(&keys.key, window, cx)
            }
            _ if self.picker.column.is_focused(window) => {
                plain && self.column_key(&keys.key, window, cx)
            }
            key if self
                .picker_search
                .read(cx)
                .focus_handle(cx)
                .is_focused(window) =>
            {
                plain && self.search_key(key, window, cx)
            }
            _ => false,
        };
        if handled {
            window.prevent_default();
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn search_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match key {
            "up" | "down" => {
                let session = self.session.read(cx);
                let rows = self.picker_rows(session, cx);
                let usable: Vec<usize> =
                    (0..rows.len()).filter(|at| rows[*at].can_pick()).collect();
                if usable.is_empty() {
                    return true;
                }
                let at = usable
                    .iter()
                    .position(|at| Some(&rows[*at].key) == self.picker.highlighted.as_ref());
                let count = usable.len();
                let next = usable[match (at, key == "down") {
                    (Some(at), true) => (at + 1) % count,
                    (Some(at), false) => (at + count - 1) % count,
                    (None, true) => 0,
                    (None, false) => count - 1,
                }];
                let key = rows[next].key.clone();
                self.picker.highlighted = Some(key);
                self.picker.scroll.scroll_to_item(next);
                true
            }
            "enter" => {
                if let Some(key) = self.picker.highlighted.clone() {
                    self.pick_row(&key, window, cx);
                }
                true
            }
            "left" if self.picker_search.read(cx).value().is_empty() => {
                let session = self.session.read(cx);
                let tab = self.tab(cx);
                let mut tabs = self.rail_tabs(session, cx).into_iter();
                let at = tabs.position(|(provider, _)| Some(&provider.instance_id) == tab.as_ref());
                self.picker.rail_at = at.map_or(0, |at| at + 1);
                let rail = self.picker.rail.clone();
                window.focus(&rail, cx);
                true
            }
            "right" => {
                let search = self.picker_search.read(cx);
                if search.cursor() < search.value().len() {
                    return false;
                }
                // The column is the picked model's, so a highlighted one is picked first.
                let current = self
                    .effective_model(cx)
                    .map(|model| model_key(&model.instance_id, &model.model));
                match self.picker.highlighted.clone() {
                    Some(key) if key.starts_with("model:") && Some(&key) != current.as_ref() => {
                        self.pick_row(&key, window, cx);
                    }
                    _ => {
                        self.focus_column(true, window, cx);
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn rail_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let session = self.session.read(cx);
        // Favorites, the providers, "Add provider".
        let tabs: Vec<Option<(String, bool)>> = std::iter::once(Some((FAVORITES_TAB.into(), true)))
            .chain(
                self.rail_tabs(session, cx)
                    .into_iter()
                    .map(|(provider, opens)| Some((provider.instance_id.clone(), opens))),
            )
            .chain([None])
            .collect();
        let opens = |at: usize| tabs[at].as_ref().is_none_or(|(_, opens)| *opens);
        let count = tabs.len();
        let at = self.picker.rail_at.min(count - 1);
        match key {
            "up" | "down" => {
                let step = if key == "down" { 1 } else { count - 1 };
                let mut next = (at + step) % count;
                while !opens(next) {
                    next = (next + step) % count;
                }
                self.picker.rail_at = next;
            }
            "right" => self
                .picker_search
                .update(cx, |search, cx| search.focus(window, cx)),
            "enter" | "space" => match tabs[at].clone() {
                Some((tab, true)) => self.open_tab(tab, window, cx),
                Some(_) => {}
                None => self.add_provider(window, cx),
            },
            _ => return false,
        }
        true
    }

    fn column_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let options = self.picked_traits(cx);
        let locked = self.levels_locked(&options, cx);
        let cells = self.cells(&options, cx);
        let at = self.picker.column_at.min(cells.len().saturating_sub(1));
        let usable = |at: usize| !(locked && matches!(cells[at], Cell::Level { .. }));
        match key {
            "left" => self
                .picker_search
                .update(cx, |search, cx| search.focus(window, cx)),
            "up" | "down" => {
                let next = if key == "down" {
                    (at + 1..cells.len()).find(|at| usable(*at))
                } else {
                    (0..at).rev().find(|at| usable(*at))
                };
                self.picker.column_at = next.unwrap_or(at);
            }
            "right" if matches!(cells.get(at), Some(Cell::Menu(_))) => {
                self.press_cell(at, window, cx);
            }
            "enter" | "space" => self.press_cell(at, window, cx),
            _ if key.chars().count() == 1 => {
                let found = (at + 1..cells.len()).chain(0..=at).find(|at| {
                    matches!(cells.get(*at), Some(Cell::Level { label, .. })
                        if usable(*at) && label.to_lowercase().starts_with(key))
                });
                match found {
                    Some(found) => self.picker.column_at = found,
                    None => return false,
                }
            }
            _ => return false,
        }
        true
    }

    fn add_provider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_picker_open(false, window, cx);
        self.session.update(cx, |_, cx| {
            cx.emit(OpenSettings(ADD_PROVIDER));
        });
    }

    fn picker_rail(&self, theme: &Theme, window: &Window, cx: &Context<Self>) -> gpui_kit::Div {
        let session = self.session.read(cx);
        let tab = self.tab(cx);
        let hover = theme.foreground.opacity(0.1);
        let at = (self.picker.rail.is_focused(window)).then_some(self.picker.rail_at);
        let button = |id: SharedString, place: usize, opens: bool| {
            div()
                .id(id)
                .relative()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(dp(36.))
                .rounded(dp(6.))
                .when(at == Some(place), |button| button.bg(hover))
                .map(|button| {
                    if opens {
                        button.cursor_pointer().hover(move |style| style.bg(hover))
                    } else {
                        button
                            .opacity(0.5)
                            .cursor(gpui_kit::CursorStyle::OperationNotAllowed)
                    }
                })
        };
        let tabs = self.rail_tabs(session, cx);
        let last = tabs.len() + 1;
        let providers = tabs
            .into_iter()
            .enumerate()
            .map(|(index, (provider, opens))| {
                let id = provider.instance_id.clone();
                let lit = tab.as_ref() == Some(&id);
                let accented = provider.extra.get("accentColor").is_some();
                let badge = Badge {
                    reach: 2.,
                    height: if accented { 12. } else { 14. },
                    edge: if lit { theme.background } else { theme.popover },
                };
                let glyph = account_icon(&id, session, dp(20.), 1., badge, theme);
                let tip = if ready(provider) {
                    provider_name(provider)
                } else {
                    describe(provider)
                };
                button(format!("rail-{id}").into(), index + 1, opens)
                    .child(glyph)
                    .when(tab.as_ref() == Some(&id), |item| {
                        item.child(rail_indicator(theme))
                    })
                    .tip_left(8., tip, Vec::new())
                    .when(opens, |button| {
                        button.on_click(cx.listener(move |this, _, window, cx| {
                            this.open_tab(id.clone(), window, cx);
                        }))
                    })
            })
            .collect::<Vec<_>>();
        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(dp(44.))
            .bg(theme.muted.opacity(0.3))
            .track_focus(&self.picker.rail)
            .child(
                div()
                    .id("model-providers")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .gap_1()
                    .p_1()
                    .overflow_y_scroll()
                    .child(
                        button("rail-favorites".into(), 0, true)
                            .child(icon("star-filled", dp(20.), theme.foreground))
                            .when(tab.as_deref() == Some(FAVORITES_TAB), |item| {
                                item.child(rail_indicator(theme))
                            })
                            .tip_left(8., t("Favorites"), Vec::new())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_tab(FAVORITES_TAB.to_owned(), window, cx);
                            })),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w_full()
                            .h(px(1.))
                            .bg(theme.border.opacity(0.7)),
                    )
                    .children(providers),
            )
            .child(
                div().flex_none().px_1().pb_1().child(
                    button("rail-add".into(), last, true)
                        .child(icon("plus", dp(20.), theme.muted_foreground))
                        .tip_left(8., t("Add provider"), Vec::new())
                        .on_click(cx.listener(|this, _, window, cx| this.add_provider(window, cx))),
                ),
            )
    }

    fn picker_row(
        &self,
        index: usize,
        row: &Row,
        jump: Option<usize>,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let session = self.session.read(cx);
        let lit = self.picker.highlighted.as_ref() == Some(&row.key);
        let (key, moved) = (row.key.clone(), row.key.clone());
        let group = SharedString::from(format!("row-{}", row.key));
        let muted = theme.muted_foreground;
        let shell = div()
            .id(group.clone())
            .group(group.clone())
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .min_h(dp(28.))
            .px_2()
            .py_1()
            .rounded(dp(4.))
            .text_sm()
            .text_color(theme.foreground)
            .when(lit, |shell| shell.bg(theme.foreground.opacity(0.09)))
            .when(!row.can_pick(), |shell| {
                shell
                    .opacity(0.64)
                    .cursor(gpui_kit::CursorStyle::OperationNotAllowed)
            })
            .when(row.can_pick(), |shell| {
                shell
                    .cursor_pointer()
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if this.picker.highlighted.as_ref() != Some(&moved) {
                            this.picker.highlighted = Some(moved.clone());
                            cx.notify();
                        }
                    }))
                    // The search keeps the focus under a press.
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pick_row(&key, window, cx);
                    }))
            });
        let (provider, model) = match row.line {
            Line::Older { open } => {
                let ink = if lit { theme.foreground } else { muted };
                return shell
                    .text_color(ink)
                    .child(if open {
                        meaning(0x7c8d_8879_807f_87f4, "Show less")
                    } else {
                        meaning(0x3133_9673_e5f0_d894, "Show more")
                    })
                    .into_any_element();
            }
            Line::Backend {
                name,
                unusable,
                models,
                open,
            } => {
                return shell
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().min_w_0().truncate().child(name.to_owned()))
                                    .children(unusable.map(|_| {
                                        let label = meaning(0x15d6_b137_becb_ec62, "Unavailable");
                                        small_badge(label, theme)
                                    })),
                            )
                            .child(div().mt_1().text_xs().text_color(muted).child(
                                unusable.map_or_else(
                                    || counted(models, "{n} model", "{n} models"),
                                    str::to_owned,
                                ),
                            )),
                    )
                    .children(unusable.is_none().then(|| {
                        let glyph = if open {
                            "chevron-down"
                        } else {
                            "chevron-right"
                        };
                        icon(glyph, dp(16.), muted)
                    }))
                    .into_any_element();
            }
            Line::Model(provider, model) => (provider, model),
        };
        let favorite = session.is_favorite(&provider.instance_id, &model.slug);
        let current = self.effective_model(cx);
        let picked = current.is_some_and(|current| {
            current.instance_id == provider.instance_id && current.model == model.slug
        });
        let star_hides = !favorite
            || self.picker_search.read(cx).value().trim().is_empty()
                && self.tab(cx).as_deref() == Some(FAVORITES_TAB);
        let star = (provider.instance_id.clone(), model.slug.clone());
        let accent = theme.accent;
        shell
            .child(account_icon(
                &provider.instance_id,
                session,
                dp(16.),
                1.,
                Badge {
                    reach: 2.,
                    height: 12.,
                    edge: theme.popover,
                },
                theme,
            ))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(div().min_w_0().truncate().child(model.name.clone()))
                    .children(picked.then(|| icon("check", dp(14.), muted)))
                    .children(backend(model).map(|name| {
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(muted.opacity(0.7))
                            .child(name.to_owned())
                    }))
                    .children(
                        (model.extra.get("badge").is_some_and(|badge| badge == "new")).then(|| {
                            div()
                                .flex_none()
                                .rounded(dp(4.))
                                .border_1()
                                .border_color(theme.primary.opacity(0.35))
                                .bg(theme.primary.opacity(0.15))
                                .px(dp(2.))
                                .py(px(1.))
                                .text_size(dp(10.))
                                .line_height(dp(10.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme.info_foreground)
                                .child(meaning(0x9c02_cb24_8837_23b8, "New").to_uppercase())
                        }),
                    )
                    .children(flag(model, "isUnavailable").then(|| unavailable_badge(theme))),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(dp(6.))
                    .child(
                        // Filled when starred; otherwise, and always in Favorites, only on the
                        // row that is lit.
                        div()
                            .id("favorite")
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .size(dp(24.))
                            .rounded(dp(6.))
                            .hover(move |style| style.bg(accent))
                            .when(star_hides && !lit, |button| {
                                button
                                    .invisible()
                                    .group_hover(group, gpui_kit::StyleRefinement::visible)
                            })
                            .tip(if favorite {
                                t("Remove from favorites")
                            } else {
                                t("Add to favorites")
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                let (provider, model) = &star;
                                this.session.update(cx, |session, cx| {
                                    session.toggle_favorite(provider, model, cx);
                                });
                            }))
                            .child(if favorite {
                                icon("star-filled", dp(12.), theme.warning)
                            } else {
                                icon("star", dp(12.), muted)
                            }),
                    )
                    .children(
                        jump.and_then(|jump| jump_label(jump, cx))
                            .map(|label| kbd(label, theme)),
                    ),
            )
            .when(index > 0, |row| row.mt(dp(2.)))
            .into_any_element()
    }

    /// The models, the search above them, and what to do about a provider without any.
    fn picker_list(&self, theme: &Theme, window: &Window, cx: &Context<Self>) -> gpui_kit::Div {
        let session = self.session.read(cx);
        let search = self.picker_search.read(cx);
        let searching = !search.value().trim().is_empty();
        let focused = search.focus_handle(cx).is_focused(window);
        let rows = self.picker_rows(session, cx);
        let empty = rows.is_empty();
        let mut models = 0;
        let drawn: Vec<AnyElement> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let jump = matches!(row.line, Line::Model(..)).then(|| {
                    models += 1;
                    models
                });
                self.picker_row(index, row, jump, theme, cx)
            })
            .collect();
        let tab = self.tab(cx);
        let favorites = tab.as_deref() == Some(FAVORITES_TAB);
        let setups: Vec<&ServerProvider> = (session.project_providers(cx))
            .filter(|provider| {
                !searching
                    && offers_setup(provider)
                    && (Some(&provider.instance_id) == tab.as_ref() || favorites && empty)
            })
            .collect();
        let several = setups.len() > 1;
        let line = theme.border.opacity(0.7);
        let muted = theme.muted_foreground;
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .bg(theme.muted.opacity(0.4))
            // `ComboboxSearchInput`: an underline that takes the ring colour while focused.
            .child(
                div().flex_none().px_3().pt(dp(9.)).child(
                    div()
                        .relative()
                        .pb(dp(6.))
                        .border_b_1()
                        .border_color(if focused { theme.primary } else { line })
                        .child(div().absolute().top(dp(5.)).left_0().child(icon(
                            "search",
                            dp(16.),
                            muted.opacity(0.55),
                        )))
                        .child(
                            div().flex().items_center().h(dp(26.)).child(
                                Input::new(&self.picker_search)
                                    .appearance(false)
                                    .xsmall()
                                    .pl(dp(20.))
                                    .pr_0()
                                    .text_sm(),
                            ),
                        ),
                ),
            )
            .when(!empty, |list| {
                list.child(
                    div()
                        .id("model-list")
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&self.picker.scroll)
                        .px_3()
                        .pt(dp(11.))
                        .pb(dp(10.))
                        .children(drawn),
                )
            })
            .when(empty && setups.is_empty(), |list| {
                list.child(div().p_2().text_sm().text_center().text_color(muted).child(
                    if favorites && !searching {
                        t("No favorites yet")
                    } else {
                        t("No models found")
                    },
                ))
            })
            .when(!setups.is_empty(), |list| {
                let ink = theme.foreground;
                list.child(
                    div()
                        .id("model-setup")
                        .flex_none()
                        .max_h(dp(176.))
                        .overflow_y_scroll()
                        .border_t_1()
                        .border_color(line)
                        .p_2()
                        .children(setups.into_iter().enumerate().map(|(index, provider)| {
                            div()
                                .px_1()
                                .py(dp(6.))
                                .text_xs()
                                .line_height(dp(16.5))
                                .child(
                                    div()
                                        .text_color(muted)
                                        .line_clamp(3)
                                        .text_ellipsis()
                                        .child(status_message(provider)),
                                )
                                .child(
                                    div()
                                        .id(("model-setup", index))
                                        .mt_1()
                                        .text_color(ink)
                                        .underline()
                                        .cursor_pointer()
                                        .child(if several {
                                            tr!(
                                                "Set up {provider}",
                                                provider = provider_name(provider)
                                            )
                                        } else {
                                            t("Open provider setup").to_owned()
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.set_picker_open(false, window, cx);
                                            this.session.update(cx, |_, cx| {
                                                cx.emit(OpenSettings("/settings/providers"));
                                            });
                                        })),
                                )
                        })),
                )
            })
    }

    fn picker_column(&self, theme: &Theme, window: &Window, cx: &Context<Self>) -> gpui_kit::Div {
        let session = self.session.read(cx);
        let current = self.effective_model(cx);
        let picked = (current.as_ref()).and_then(|current| Self::catalog(session, current));
        let name = picked.map_or_else(String::new, |(provider, model)| {
            let short = model.short_name.as_deref();
            crate::model_name::trigger_name(&model.name, short, &provider.driver)
        });
        let options = self.picked_traits(cx);
        let parts = traits::layout(&options);
        let heading = match parts.effort {
            Some(effort) => effort.label.clone(),
            None if parts.others.is_empty() => meaning(0x3fbd_7249_c987_df12, "Effort").to_owned(),
            None => meaning(0xd8f1_9562_174b_57a4, "Options").to_owned(),
        };
        let locked = self.levels_locked(&options, cx);
        let cells = self.cells(&options, cx);
        let line = theme.border.opacity(0.7);
        let (muted, hover) = (theme.muted_foreground, theme.foreground.opacity(0.09));
        let at = (self.picker.column.is_focused(window)).then_some(self.picker.column_at);
        let levels = cells
            .iter()
            .filter(|cell| matches!(cell, Cell::Level { .. }))
            .count();
        let nothing = cells.is_empty();
        let rows = cells.into_iter().enumerate().map(|(index, cell)| {
            let row = div()
                .id(("effort", index))
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .min_h(dp(32.))
                .px_2()
                .rounded(dp(4.))
                .text_sm()
                .text_color(theme.foreground)
                .cursor_pointer()
                .when(at == Some(index), |row| row.bg(hover))
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.press_cell(index, window, cx);
                }));
            let named = |option: &Trait, value: String| {
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(muted)
                            .child(option.label.clone()),
                    )
                    .child(div().truncate().child(value))
            };
            let row = match cell {
                Cell::Level {
                    label,
                    description,
                    picked,
                    is_default,
                    ..
                } => row
                    .when(locked, |row| row.opacity(0.64).cursor_not_allowed())
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .children(picked.then(|| icon("check", dp(14.), theme.foreground)))
                    .children((is_default && !picked).then(|| {
                        div()
                            .text_xs()
                            .text_color(muted.opacity(0.7))
                            .child(meaning(0x32cf_7644_d9c2_ba41, "Default"))
                    }))
                    .when_some(description, |row, text| row.tip(text.to_owned())),
                Cell::Switch(option) => {
                    let on = matches!(option.kind, Kind::Boolean(Some(true)));
                    row.py_1()
                        .child(named(option, traits::state(on).to_owned()))
                        .child(switch(("effort-switch", index), on, false, theme).tab_stop(false))
                }
                Cell::Menu(option) => {
                    let open = self.picker.menu.as_ref() == Some(&option.id);
                    let value = option.value_label().unwrap_or_default();
                    row.py_1()
                        .when(open, |row| row.bg(hover))
                        .child(named(option, value))
                        .child(icon("chevron-right", dp(14.), muted).mr(dp(-4.)))
                        .children(open.then(|| self.option_menu(option, theme, cx)))
                }
            };
            let apart = index == levels && levels > 0;
            div()
                .flex()
                .flex_col()
                .flex_none()
                .when(apart, |row| {
                    row.mt_1().pt_1().border_t_1().border_color(line)
                })
                .child(row)
                .into_any_element()
        });
        let rows: Vec<AnyElement> = rows.collect();
        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(dp(192.))
            .border_l_1()
            .border_color(line)
            .bg(theme.muted.opacity(0.4))
            .track_focus(&self.picker.column)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_start()
                    .gap_2()
                    .pt(px(1.))
                    .h(dp(33.))
                    .mt(dp(9.))
                    .mb_px()
                    .mx_3()
                    .border_b_1()
                    .border_color(line)
                    .child(div().text_sm().text_color(muted).child(heading))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_right()
                            .mt(dp(2.))
                            .text_xs()
                            .text_color(muted)
                            .child(name),
                    ),
            )
            .child(
                div()
                    .id("model-options")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap(dp(2.))
                    .px_2()
                    .pt(dp(9.))
                    .pb(dp(6.))
                    .when(locked, |column| {
                        column.child(
                            div()
                                .px_2()
                                .pb(dp(6.))
                                .text_xs()
                                .text_color(muted.opacity(0.8))
                                .child(t(
                                    "Your prompt contains \"ultrathink\" in the text. Remove it to change this option.",
                                )),
                        )
                    })
                    .when(nothing, |column| {
                        // `NoEffortRow`.
                        column.child(
                            div()
                                .flex()
                                .items_center()
                                .h(dp(32.))
                                .px_2()
                                .text_sm()
                                .text_color(muted)
                                .child(t("No effort levels")),
                        )
                    })
                    .children(rows),
            )
    }

    /// The other values of an option, beside the column.
    fn option_menu(&self, option: &Trait, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let shown = option.shown().map(str::to_owned);
        let starts = option
            .offered()
            .position(|choice| Some(&choice.id) == shown.as_ref());
        let rows = option.offered().enumerate().map(|(index, choice)| {
            let checked = Some(&choice.id) == shown.as_ref();
            let content = div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(div().truncate().child(choice.label.clone()))
                        .children(choice.description.clone().map(|text| {
                            div()
                                .line_clamp(2)
                                .text_ellipsis()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(text)
                        })),
                )
                .children(choice.is_default.then(|| {
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.7))
                        .child(meaning(0x32cf_7644_d9c2_ba41, "Default"))
                }))
                .children(menu::tick(checked, theme));
            let (id, value) = (option.id.clone(), choice.id.clone());
            menu::radio_row(("option", index), content, checked, theme).on_click(cx.listener(
                move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.picker.menu = None;
                    this.set_option(&id, &OptionValue::String(value.clone()), window, cx);
                    cx.notify();
                },
            ))
        });
        let close = cx.listener(|this: &mut Self, _: &(), _, cx| {
            this.picker.menu = None;
            cx.notify();
        });
        let surface = menu::surface(theme)
            .id("model-option-menu")
            .starts_at(starts)
            .max_w(dp(288.))
            .max_h(dp(320.))
            .children(rows)
            .on_mouse_down_out(move |_, window, cx| close(&(), window, cx));
        div()
            .absolute()
            .top_0()
            .left(dp(182.))
            .child(
                deferred(
                    gpui_kit::anchored()
                        .snap_to_window_with_margin(dp(8.))
                        .child(surface),
                )
                .with_priority(3),
            )
            .into_any_element()
    }

    /// `SpeedControl` and `UltracodeControl`.
    fn picker_speed(&self, theme: &Theme, cx: &Context<Self>) -> Vec<AnyElement> {
        let options = self.picked_traits(cx);
        let parts = traits::layout(&options);
        let segment = |id: SharedString, checked: bool, first: bool, last: bool| {
            let ink = theme.foreground;
            tabbed(div().id(id), theme)
                .flex()
                .items_center()
                .justify_center()
                .gap_1()
                .h(dp(24.))
                .px_2()
                .text_xs()
                .cursor_pointer()
                .when(first, |segment| segment.rounded_l(dp(6.)))
                .when(last, |segment| segment.rounded_r(dp(6.)))
                .text_color(if checked { ink } else { theme.muted_foreground })
                .when(checked, |segment| segment.bg(theme.input.opacity(0.72)))
                .hover(move |style| style.text_color(ink))
        };
        let track = || {
            div()
                .flex()
                .rounded(dp(8.))
                .bg(theme.input.opacity(0.4))
                .p(dp(2.))
        };
        let ink = |checked: bool| {
            if checked {
                theme.foreground
            } else {
                theme.muted_foreground
            }
        };
        let mut controls = Vec::new();
        if let Some(speed) = parts.speed {
            let choices: Vec<(OptionValue, String, String, Option<String>, bool)> =
                match &speed.kind {
                    Kind::Boolean(on) => [false, true]
                        .map(|value| {
                            let (name, label) = if value {
                                ("Fast", meaning(0x0ed6_45b9_3e33_d0b7, "Fast"))
                            } else {
                                ("Standard", meaning(0x12cf_096d_c7f9_3d43, "Standard"))
                            };
                            let checked = (*on == Some(true)) == value;
                            let value = OptionValue::Bool(value);
                            (value, name.to_owned(), label.to_owned(), None, checked)
                        })
                        .to_vec(),
                    Kind::Select { .. } => (speed.offered())
                        .map(|choice| {
                            (
                                OptionValue::String(choice.id.clone()),
                                choice.label.clone(),
                                choice.label.clone(),
                                choice.description.clone(),
                                speed.shown() == Some(choice.id.as_str()),
                            )
                        })
                        .collect(),
                };
            let count = choices.len();
            let segments = choices.into_iter().enumerate().map(
                |(index, (value, name, label, description, checked))| {
                    let id = speed.id.clone();
                    let bolt = matches!(name.as_str(), "Fast" | "Ultrafast")
                        .then(|| traits::bolt(name == "Ultrafast", ink(checked), theme.popover));
                    segment(
                        format!("speed-{index}").into(),
                        checked,
                        index == 0,
                        index + 1 == count,
                    )
                    .children(bolt)
                    .child(label)
                    .when_some(description, Tipped::tip)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_option(&id, &value, window, cx);
                    }))
                },
            );
            controls.push(track().children(segments).into_any_element());
        }
        if let Some(option) = parts.ultracode {
            let on = matches!(option.kind, Kind::Boolean(Some(true)));
            let id = option.id.clone();
            controls.push(
                track()
                    .child(
                        segment("ultracode".into(), on, true, true)
                            .child(icon("workflow", dp(12.), ink(on)))
                            .child(option.label.clone())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.set_option(&id, &OptionValue::Bool(!on), window, cx);
                            })),
                    )
                    .into_any_element(),
            );
        }
        controls
    }

    pub(super) fn model_picker(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let searching = !self.picker_search.read(cx).value().trim().is_empty();
        let hover = theme.foreground.opacity(0.09);
        let (mode_label, mode_icon) = crate::ui::runtime_mode_label(self.runtime_modes(cx).0);
        let permissions_open = self.picker_permissions.read(cx).open;
        let mode_ink = if permissions_open {
            theme.foreground
        } else {
            theme.muted_foreground
        };
        let line = theme.border.opacity(0.7);
        div()
            .id("model-picker")
            .key_context(CONTEXT)
            .occlude()
            .flex()
            .flex_col()
            .w(dp(554.))
            .h(dp(393.))
            .rounded(radius())
            .border_1()
            .border_color(theme.border)
            .bg(theme.glass)
            .overflow_hidden()
            .shadow_lg()
            .map(crate::ui::css_blur)
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if this.picker.menu.is_none() {
                    this.picker_open = false;
                    cx.notify();
                }
            }))
            .capture_key_down(cx.listener(Self::picker_key))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .when(!searching, |body| {
                        body.child(self.picker_rail(theme, window, cx))
                            .child(div().flex_none().w(px(1.)).h_full().bg(line))
                    })
                    .child(self.picker_list(theme, window, cx))
                    .child(self.picker_column(theme, window, cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .h(dp(45.))
                    .px_3()
                    .border_t_1()
                    .border_color(line)
                    .bg(theme.muted.opacity(0.4))
                    .children(self.picker_speed(theme, cx))
                    .child(div().flex_1())
                    .child(
                        div()
                            .relative()
                            .child(
                                tabbed(div().id("picker-permissions"), theme)
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .h(dp(28.))
                                    .px_2()
                                    .rounded(dp(6.))
                                    .text_xs()
                                    .text_color(mode_ink)
                                    .cursor_pointer()
                                    .when(permissions_open, |button| button.bg(hover))
                                    .hover(move |style| style.bg(hover))
                                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                        let hovered = *hovered;
                                        this.picker_permissions
                                            .update(cx, |menu, _| menu.over_trigger = hovered);
                                    }))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let menu = this.picker_permissions.clone();
                                        this.toggle_permissions(&menu, window, cx);
                                    }))
                                    .child(icon(mode_icon, dp(14.), mode_ink))
                                    .child(mode_label)
                                    .child(icon("chevron-up", dp(12.), mode_ink)),
                            )
                            .when(permissions_open, |anchor| {
                                anchor.child(
                                    deferred(
                                        div()
                                            .absolute()
                                            .bottom(dp(32.))
                                            .right_0()
                                            .child(self.picker_permissions.clone()),
                                    )
                                    .with_priority(2),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }
}

impl Row<'_> {
    fn can_pick(&self) -> bool {
        !matches!(
            self.line,
            Line::Backend {
                unusable: Some(_),
                ..
            }
        )
    }
}

/// `shouldOfferModelPickerSetup`.
fn offers_setup(provider: &ServerProvider) -> bool {
    provider.enabled
        && provider.status != ProviderStatus::Disabled
        && has_setup(provider)
        && (!ready(provider)
            || !provider.installed
            || provider.auth.status == "unauthenticated"
            || !provider
                .models
                .iter()
                .any(|model| !flag(model, "isUnavailable")))
}

fn jump_label(jump: usize, cx: &App) -> Option<String> {
    const KEYS: [&str; JUMPS] = [
        "mod+1", "mod+2", "mod+3", "mod+4", "mod+5", "mod+6", "mod+7", "mod+8", "mod+9",
    ];
    let default = KEYS.get(jump - 1)?;
    let spec = crate::keybindings::shortcut(&format!("modelPicker.jump.{jump}"), default, cx)?;
    Some(crate::keybindings::label(&spec))
}

/// `Badge variant="outline" size="sm"`.
fn small_badge(label: &'static str, theme: &Theme) -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .h(dp(16.))
        .px(dp(3.))
        .rounded(dp(4.))
        .border_1()
        .border_color(theme.input)
        .bg(if theme.is_dark() {
            theme.input.opacity(0.32)
        } else {
            theme.background
        })
        .text_size(dp(10.))
        .line_height(dp(10.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(label)
}

/// `RUNTIME_MODEL_CATALOG_DRIVERS`: these find their models as they run, so a chosen one can be
/// missing for a while.
const FINDS_MODELS: [&str; 4] = ["antigravity", "cursor", "pi", "acpRegistry"];

/// Whether the chosen model is not on offer (`appendUnavailableDynamicModelSelection`).
pub(super) fn is_unavailable(session: &Session, selection: &ModelSelection) -> bool {
    if let Some((_, model)) = Composer::catalog(session, selection) {
        return flag(model, "isUnavailable");
    }
    let mut providers = session.providers.iter();
    let provider = providers.find(|provider| provider.instance_id == selection.instance_id);
    provider.is_some_and(|provider| {
        let driver = provider.driver.as_str();
        let names_default = matches!(
            (driver, selection.model.as_str()),
            ("antigravity", "antigravity-default") | ("acpRegistry", "default")
        );
        FINDS_MODELS.contains(&driver) && !selection.model.trim().is_empty() && !names_default
    })
}

pub(super) fn unavailable_badge(theme: &Theme) -> gpui_kit::Div {
    small_badge(meaning(0x5c07_d8f2_e865_bc06, "Unavailable"), theme)
}
