//! `ProviderSettingsPanel` (`EnvironmentProviderSettings`): the provider instance list beside the
//! selected instance's editor (`ProviderInstanceCard`), then Usage providers, Text generators and
//! Advanced. Labels, runtime fields and environment fields are exported from the web's own
//! provider client registry into `assets/settings/providers.json`.

use std::sync::LazyLock;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, deferred, div, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::config::{ProviderStatus, ServerProvider};
use t3_client::t3_protocol::shell::ServerKey;

use crate::i18n::{shown, t};
use crate::prefs::dp;
use crate::settings::lock::area;
use crate::settings::value_source::layer;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView};
use crate::theme::Theme;
use crate::ui::Tipped as _;
use crate::ui::icon;

static META: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../assets/settings/providers.json"))
        .unwrap_or_default()
});

/// `providerClients.definitions`, in registry order.
pub const DRIVERS: [&str; 10] = [
    "codex",
    "claudeAgent",
    "cursor",
    "fx",
    "opencode",
    "antigravity",
    "kiro",
    "muse",
    "pi",
    "acpRegistry",
];

/// `PROVIDER_PRESENTATION`: drivers whose usage T3 Code can read.
const READS_USAGE: [&str; 8] = [
    "codex",
    "claudeAgent",
    "grok",
    "cursor",
    "opencode",
    "antigravity",
    "pi",
    "muse",
];

/// `DEFAULT_DISABLED_PROVIDER_DRIVERS`.
const DEFAULT_DISABLED: [&str; 7] = [
    "cursor",
    "fx",
    "kiro",
    "muse",
    "pi",
    "opencode",
    "antigravity",
];

fn meta(driver: &str) -> Option<&'static Value> {
    META.get(driver).filter(|value| value.is_object())
}

pub fn driver_label(driver: &str) -> String {
    meta(driver)
        .and_then(|meta| meta["label"].as_str())
        .unwrap_or(driver)
        .to_owned()
}

const INSTANCES: &str = "providerInstances";
const PROJECT_PROVIDERS: &str = "projectProviderInstanceOverrides";

/// `resolveProviderInstanceEnabled`.
pub fn instance_enabled(instance: &Value) -> bool {
    let driver = instance["driver"].as_str().unwrap_or_default();
    if driver == "grok" {
        return false;
    }
    let config_enabled = instance["config"]["enabled"].as_bool();
    let enabled = instance["enabled"].as_bool();
    if enabled == Some(false) || config_enabled == Some(false) {
        return false;
    }
    enabled
        .or(config_enabled)
        .unwrap_or(!DEFAULT_DISABLED.contains(&driver))
}

/// `providerInstanceName`.
fn instance_name(instance: &Value) -> String {
    instance["displayName"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| driver_label(instance["driver"].as_str().unwrap_or_default()))
}

fn config_string(config: &Value, key: &str) -> Option<String> {
    config[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// One row of the list (`InstanceRow`).
#[derive(Clone)]
struct InstanceRow {
    id: String,
    driver: String,
    /// The saved instance, or `{driver}` for a default slot never configured.
    instance: Value,
    is_default: bool,
    is_dirty: bool,
}

/// The rows `EnvironmentProviderSettings` lists: each driver's default slot (Codex and Claude
/// always; others once configured or enabled), then that driver's extra instances, then
/// instances of drivers this build doesn't know.
fn instance_rows(settings: &Value, providers: &[ServerProvider]) -> Vec<InstanceRow> {
    let instances = settings["providerInstances"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let visible: Vec<&str> = DRIVERS
        .iter()
        .copied()
        .filter(|driver| {
            *driver != "cursor"
                || providers
                    .iter()
                    .any(|provider| *provider.instance_id == *"cursor")
        })
        .collect();
    let mut rows = Vec::new();
    for driver in &visible {
        let has_default_instance = meta(driver)
            .and_then(|meta| meta["hasDefaultInstance"].as_bool())
            .unwrap_or(true);
        let explicit = instances.get(*driver).cloned();
        let taken = explicit
            .as_ref()
            .is_some_and(|instance| instance["driver"].as_str() != Some(driver));
        let dirty = explicit.is_some();
        let instance = explicit
            .clone()
            .unwrap_or_else(|| json!({ "driver": driver }));
        if (has_default_instance || dirty)
            && !taken
            && (*driver == "codex"
                || *driver == "claudeAgent"
                || dirty
                || instance_enabled(&instance))
        {
            rows.push(InstanceRow {
                id: (*driver).to_owned(),
                driver: (*driver).to_owned(),
                instance,
                is_default: true,
                is_dirty: dirty,
            });
        }
        for (id, instance) in &instances {
            if id == driver || instance["driver"].as_str() != Some(driver) {
                continue;
            }
            rows.push(InstanceRow {
                id: id.clone(),
                driver: (*driver).to_owned(),
                instance: instance.clone(),
                is_default: false,
                is_dirty: false,
            });
        }
    }
    for (id, instance) in &instances {
        let driver = instance["driver"].as_str().unwrap_or_default();
        if visible.contains(&driver) {
            continue;
        }
        rows.push(InstanceRow {
            id: id.clone(),
            driver: driver.to_owned(),
            instance: instance.clone(),
            is_default: false,
            is_dirty: false,
        });
    }
    rows
}

#[derive(Clone, Copy, PartialEq)]
enum StatusKey {
    Disabled,
    Error,
    Neutral,
    Ready,
    Warning,
}

fn extra<'a>(provider: &'a ServerProvider, key: &str) -> &'a Value {
    provider.extra.get(key).unwrap_or(&Value::Null)
}

fn auth_extra<'a>(provider: &'a ServerProvider, key: &str) -> &'a Value {
    provider.auth.extra.get(key).unwrap_or(&Value::Null)
}

/// `isAntigravitySignInUnchecked`.
fn antigravity_sign_in_unchecked(provider: &ServerProvider) -> bool {
    let auth_type = auth_extra(provider, "type").as_str();
    provider.driver == "antigravity"
        && provider.installed
        && provider.status == ProviderStatus::Warning
        && provider.auth.status == "unknown"
        && matches!(auth_type, None | Some("oauth-personal" | "oauth-business"))
}

/// `getProviderStatusKey`.
fn status_key(provider: Option<&ServerProvider>, enabled: bool) -> StatusKey {
    if !enabled {
        return StatusKey::Disabled;
    }
    match provider {
        None => StatusKey::Warning,
        Some(provider) if !provider.enabled => StatusKey::Disabled,
        Some(provider) if antigravity_sign_in_unchecked(provider) => StatusKey::Neutral,
        Some(provider) => match provider.status {
            ProviderStatus::Ready => StatusKey::Ready,
            ProviderStatus::Warning => StatusKey::Warning,
            ProviderStatus::Error => StatusKey::Error,
            ProviderStatus::Disabled => StatusKey::Disabled,
        },
    }
}

/// `providerAuthLabel`.
fn auth_label(provider: &ServerProvider) -> Option<String> {
    let auth_type = auth_extra(provider, "type").as_str();
    if auth_type == Some("customEndpoint") {
        return Some(t("Custom API endpoint").into());
    }
    auth_extra(provider, "label")
        .as_str()
        .or(auth_type)
        .map(str::to_owned)
}

/// `getProviderSummary`: headline and detail.
/// `getProviderSummary`: the status and what explains it.
pub fn summary(provider: Option<&ServerProvider>, enabled: bool) -> (String, Option<String>) {
    if !enabled {
        return (
            crate::i18n::meaning(0x9c87_9fc1_e772_51e8, "Disabled").into(),
            None,
        );
    }
    let Some(provider) = provider else {
        return (
            t("Checking provider status").into(),
            Some(
                t("Waiting for the server to report installation and authentication details.")
                    .into(),
            ),
        );
    };
    let message = provider.message.clone();
    if !provider.enabled || provider.status == ProviderStatus::Disabled {
        return (
            crate::i18n::meaning(0x9c87_9fc1_e772_51e8, "Disabled").into(),
            Some(message.unwrap_or_else(|| {
                t("This provider is installed but disabled for new sessions in T3 Code.").into()
            })),
        );
    }
    if !provider.installed {
        return (
            t("Not found").into(),
            Some(message.unwrap_or_else(|| t("CLI not detected on PATH.").into())),
        );
    }
    if provider.auth.status == "unauthenticated" {
        return (
            auth_label(provider).map_or_else(
                || t("Not authenticated").into(),
                |label| tr!("Not authenticated · {method}", method = label),
            ),
            message,
        );
    }
    if antigravity_sign_in_unchecked(provider) {
        return (t("Installed · Sign-in not checked").into(), message);
    }
    match provider.status {
        ProviderStatus::Warning => (
            t("Needs attention").into(),
            Some(message.unwrap_or_else(|| {
                t("The provider is installed, but the server could not fully verify it.").into()
            })),
        ),
        ProviderStatus::Error => (
            crate::i18n::meaning(0x9319_5db6_f630_12c0, "Unavailable").into(),
            Some(message.unwrap_or_else(|| t("The provider failed its startup checks.").into())),
        ),
        _ if provider.auth.status == "authenticated" => (
            auth_label(provider).map_or_else(
                || t("Authenticated").into(),
                |label| tr!("Authenticated · {detail}", detail = label),
            ),
            message,
        ),
        _ => (
            crate::i18n::meaning(0xc3d8_eeb0_eb52_e4da, "Available").into(),
            message,
        ),
    }
}

/// `getProviderVersionLabel`.
fn version_label(version: Option<&str>) -> Option<String> {
    let version = version.filter(|version| !version.is_empty())?;
    if let Some(rest) = version.strip_prefix("agy_acp_server_") {
        let date = rest.split('_').next().unwrap_or_default();
        if date.len() == 8 && date.chars().all(|c| c.is_ascii_digit()) {
            let candidate = rest.split('_').nth(2);
            return Some(format!(
                "{}-{}-{}{}",
                &date[..4],
                &date[4..6],
                &date[6..],
                candidate.map(|c| format!(" {c}")).unwrap_or_default()
            ));
        }
    }
    Some(if version.starts_with(|c: char| c.is_ascii_digit()) {
        format!("v{version}")
    } else {
        version.to_owned()
    })
}

fn status_dot(key: StatusKey, theme: &Theme) -> Option<AnyElement> {
    let color = match key {
        StatusKey::Warning => theme.warning,
        StatusKey::Error => theme.destructive,
        _ => return None,
    };
    Some(
        div()
            .flex_none()
            .size(dp(6.))
            .rounded_full()
            .bg(color)
            .into_any_element(),
    )
}

/// Saves one instance (`persistProviderInstance` upsert), shown at once, put back on failure.
pub fn persist(view: &mut SettingsView, id: &str, instance: Value, cx: &mut Context<SettingsView>) {
    persist_instance(view, id, instance, cx);
}

fn persist_instance(
    view: &mut SettingsView,
    id: &str,
    instance: Value,
    cx: &mut Context<SettingsView>,
) {
    mutate_instance(
        view,
        json!({ "operation": "upsert", "instanceId": id, "instance": instance }),
        t("Could not update provider instance"),
        cx,
    );
}

fn mutate_instance(
    view: &mut SettingsView,
    mutation: Value,
    failure: &'static str,
    cx: &mut Context<SettingsView>,
) {
    let id = mutation["instanceId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    view.session.update(cx, |session, cx| {
        let previous = session.server_settings.clone();
        if !session.server_settings["providerInstances"].is_object() {
            session.server_settings["providerInstances"] = json!({});
        }
        match mutation["operation"].as_str() {
            Some("remove") => {
                if let Some(map) = session.server_settings["providerInstances"].as_object_mut() {
                    map.remove(&id);
                }
            }
            _ => session.server_settings["providerInstances"][&id] = mutation["instance"].clone(),
        }
        cx.notify();
        session.rpc(
            "server.updateSettings",
            json!({ "patch": {}, "providerInstanceMutation": mutation }),
            cx,
            move |session, result, cx| {
                if let Err(error) = result {
                    session.server_settings = previous;
                    crate::toast::show(
                        crate::toast::Toast::new(crate::toast::Kind::Error, failure)
                            .description(error),
                        cx,
                    );
                }
            },
        );
    });
    cx.notify();
}

fn with_field(instance: &Value, key: &str, value: Option<Value>) -> Value {
    let mut next = if instance.is_object() {
        instance.clone()
    } else {
        json!({})
    };
    if let Some(map) = next.as_object_mut() {
        match value {
            Some(value) => {
                map.insert(key.to_owned(), value);
            }
            None => {
                map.remove(key);
            }
        }
    }
    next
}

/// `@min-[48rem]/providers:h-[min(44rem,calc(100dvh-11rem))]`, at least 32rem.
fn card_height(window: &Window) -> f32 {
    let viewport: f32 = window.viewport_size().height.into();
    (viewport - 176.).clamp(512., 704.)
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let session = view.session.read(cx);
    let settings = session.server_settings.clone();
    let providers = session.providers.clone();
    let environment = session.environment_label().to_owned();
    let read_only = session.grants.deny("providers:manage");
    let rows = instance_rows(&settings, &providers);
    let selected = view
        .selected_provider
        .clone()
        .and_then(|id| rows.iter().find(|row| row.id == id).cloned())
        .or_else(|| rows.first().cloned());

    let mut list: Vec<AnyElement> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            list_row(
                view,
                row,
                providers
                    .iter()
                    .find(|provider| *provider.instance_id == *row.id),
                selected
                    .as_ref()
                    .is_some_and(|selected| selected.id == row.id),
                index == 0,
                theme,
                cx,
            )
        })
        .collect();
    let muted = theme.muted_foreground;
    let foreground = theme.foreground;
    let hover = widgets::fade(theme.muted, 0.25);
    let add_row = div()
        .id("providers-add-row")
        .when(!rows.is_empty(), |row| {
            row.border_t_1()
                .border_color(widgets::fade(theme.border, 0.5))
        })
        .flex()
        .flex_none()
        .items_center()
        .gap_3()
        .px_4()
        .py_3()
        .text_sm()
        .line_height(dp(20.))
        .text_color(muted)
        .cursor_pointer()
        .hover(move |style| style.bg(hover).text_color(foreground))
        .on_click(cx.listener(|this, _, _, cx| super::add_provider::open(this, cx)))
        .child(icon("plus", dp(16.), muted))
        .child(t("Add provider"))
        .into_any_element();
    list.extend((!read_only).then_some(add_row));
    // `@min-[48rem]/providers`: with less room the chosen provider stands under the list.
    let beside = widgets::place() + 2. >= 768.;
    let detail = selected.map(|row| {
        let live = providers
            .iter()
            .find(|provider| *provider.instance_id == *row.id)
            .cloned();
        let around = widgets::set_place(0.);
        widgets::set_place(if beside { around - 272. } else { around });
        let editor = editor(view, &row, live.as_ref(), &environment, theme, window, cx);
        widgets::set_place(around);
        editor
    });

    let checked = providers
        .iter()
        .map(|provider| provider.checked_at.clone())
        .max();
    let refreshing = view.scratch.contains_key("providers-refreshing");
    let refresh_label: AnyElement = if refreshing {
        div().child(t("Refreshing providers")).into_any_element()
    } else {
        match checked {
            Some(checked) => {
                let ago = crate::time::relative_ago(&checked, crate::time::now());
                match ago.strip_suffix(" ago") {
                    Some(value) => div()
                        .flex()
                        .child("Checked\u{a0}")
                        .child(
                            div()
                                .font_family(crate::prefs::mono_font())
                                .child(value.to_owned()),
                        )
                        .child("\u{a0}ago")
                        .into_any_element(),
                    None if ago.is_empty() => {
                        div().child(t("Checked unavailable")).into_any_element()
                    }
                    None => div()
                        .child(tr!("Checked {time}", time = ago))
                        .into_any_element(),
                }
            }
            None => div().into_any_element(),
        }
    };
    let refresh = div()
        .id("providers-refresh")
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .h(dp(24.))
        .px_2()
        .rounded(crate::theme::radius())
        .text_xs()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .cursor_pointer()
        .hover({
            let hover = theme.accent;
            let foreground = theme.foreground;
            move |style| style.bg(hover).text_color(foreground)
        })
        .tip(t("Refresh provider status"))
        .child(icon("refresh-cw", dp(14.), theme.muted_foreground))
        .child(refresh_label)
        .on_click(cx.listener(|this, _, _, cx| {
            if this.scratch.contains_key("providers-refreshing") {
                return;
            }
            this.scratch
                .insert("providers-refreshing".into(), Value::Bool(true));
            let view = cx.entity().downgrade();
            this.session.update(cx, |session, cx| {
                session.rpc(
                    "server.refreshProviders",
                    json!({ "refreshModels": true, "reloadSecrets": true }),
                    cx,
                    move |_, _, cx| {
                        let _ = view.update(cx, |view, cx| {
                            view.scratch.remove("providers-refreshing");
                            cx.notify();
                        });
                    },
                );
            });
            cx.notify();
        }));

    let add = widgets::ghost_button("providers-add", Some("plus"), None, 24., theme)
        .text_color(theme.muted_foreground)
        .tip(t("Add provider"))
        .on_click(cx.listener(|this, _, _, cx| super::add_provider::open(this, cx)));
    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .min_h(dp(28.))
        .px_4()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .text_base()
                        .line_height(dp(24.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(t("Providers")),
                )
                .when(!read_only, |title| title.child(add)),
        )
        .child(div().mr(dp(-8.)).child(refresh));
    let limited = read_only.then(|| {
        let text = tr!(
            "This session can view {environment}'s providers but can't change their settings.",
            environment
        );
        let row = Row::new(t("Limited permissions")).description(text);
        widgets::group(vec![row.render(theme)], theme)
    });
    let list_scroll = view
        .nested_scrolls
        .entry("providers-list")
        .or_default()
        .clone();
    let detail_scroll = view
        .nested_scrolls
        .entry("provider-detail")
        .or_default()
        .clone();
    let list = div()
        .id("providers-list")
        .flex()
        .flex_col()
        .flex_none()
        .border_color(widgets::fade(theme.border, 0.6))
        .bg(widgets::fade(theme.muted, 0.1))
        .children(list);
    let list = if beside {
        widgets::nested_scroll(list.w(dp(272.)).h_full().border_r_1(), &list_scroll)
    } else {
        list.border_b_1()
    };
    let detail = detail.unwrap_or_else(|| {
        div()
            .p_6()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(t("No providers configured."))
            .into_any_element()
    });
    let detail = div().flex().flex_col().flex_none().child(detail);
    let detail = if beside {
        let pane = div().id("provider-detail").flex().flex_col();
        widgets::nested_scroll(pane.flex_1().min_w_0().h_full(), &detail_scroll)
            .child(detail)
            .into_any_element()
    } else {
        detail.into_any_element()
    };
    let group = div()
        .flex()
        .map(|group| {
            if beside {
                group.h(px(card_height(window)))
            } else {
                group.flex_col()
            }
        })
        .rounded(dp(12.))
        .border_1()
        .border_color(widgets::fade(theme.border, 0.6))
        .bg(if theme.is_dark() {
            widgets::fade(theme.card, 0.4)
        } else {
            widgets::over(widgets::fade(theme.card, 0.4), theme.background)
        })
        .shadow(widgets::shadow_xs(theme))
        .overflow_hidden()
        .child(list)
        .child(detail);
    let mut sections = vec![
        div()
            .flex()
            .flex_col()
            .gap(dp(10.))
            .child(header)
            .children(limited.map(|note| note.mb(dp(-5.))))
            .child(group)
            .into_any_element(),
    ];
    sections.extend(super::provider_sections::render(
        view, &settings, theme, window, cx,
    ));
    sections
}

/// `ProviderInstanceCard mode="list"`.
fn list_row(
    view: &mut SettingsView,
    row: &InstanceRow,
    live: Option<&ServerProvider>,
    selected: bool,
    first: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let on_machine = instance_enabled(&row.instance);
    // Per project, the switch says whether its threads may use the provider.
    let project = (view.project_scope(cx).into_iter().next()).filter(|(server, _)| {
        view.host
            .read(cx)
            .machine(*server)
            .supports(PROJECT_PROVIDERS)
    });
    let own = (project.as_ref()).and_then(|(server, _)| {
        let own = view.projects_own(*server, INSTANCES, cx)?;
        own[&row.id]["enabled"].as_bool()
    });
    let enabled = own.unwrap_or(on_machine) && row.driver != "grok";
    let key = status_key(live, enabled);
    let (headline, detail) = summary(live, enabled);
    let needs_attention = matches!(key, StatusKey::Warning | StatusKey::Error);
    let compatibility = live.map(|live| extra(live, "compatibilityAdvisory"));
    let compat_status = compatibility.and_then(|c| c["status"].as_str());
    let has_compat_warning = enabled
        && matches!(compat_status, Some(status) if status != "supported" && status != "unknown");
    let inline_detail = if has_compat_warning {
        Some(
            match compat_status {
                Some("broken") => t("Incompatible"),
                Some("unsupported") => t("Unsupported"),
                _ => t("Limited support"),
            }
            .to_owned(),
        )
    } else {
        detail
    };
    let name = instance_name(&row.instance);
    let version = live.and_then(|live| version_label(live.version.as_deref()));
    let group = SharedString::from(format!("provider-row-{}", row.id));
    let hover = widgets::fade(theme.muted, 0.25);
    let id = row.id.clone();
    let instance = row.instance.clone();
    let switch = view.switch(
        &format!("provider-enable-{}", row.id),
        enabled,
        {
            let project = project.is_some();
            move |this, cx| {
                if project {
                    allow_in_project(this, &id, Some(!enabled), cx);
                    return;
                }
                let next = with_field(&instance, "enabled", Some(Value::Bool(!enabled)));
                persist_instance(this, &id, next, cx);
            }
        },
        theme,
        cx,
    );
    let source = own.map(|own| project_source(view, &row.id, own, on_machine, theme, cx));
    let grants = &view.session.read(cx).grants;
    let read_only =
        grants.deny("providers:manage") || project.is_some() && grants.deny("settings:write");
    let switch = area(
        SharedString::from(format!("provider-switch-{}", row.id)),
        switch,
        read_only,
        true,
    );
    let grok = row.driver == "grok";
    let select_id = row.id.clone();
    div()
        .id(SharedString::from(format!("provider-{}", row.id)))
        .group(group.clone())
        .relative()
        // The web's rows are 72px with the line between them on top.
        .when(!first, |row| {
            let line = div().absolute().top_0().left_0().w_full().h(px(1.));
            row.child(line.bg(widgets::fade(theme.border, 0.5)))
        })
        .flex()
        .flex_none()
        .items_center()
        .gap_3()
        .min_h(dp(72.))
        .px_4()
        .pt_3()
        // A row grows by its line only when its text needs more than 72px.
        .pb(dp(if first { 12. } else { 13. }))
        .cursor_pointer()
        .when(selected, |row| {
            row.bg(widgets::fade(theme.foreground, 0.06))
        })
        .when(!selected, |row| row.hover(move |style| style.bg(hover)))
        .on_click(cx.listener(move |this, _, _, cx| {
            if this.selected_provider.as_ref() != Some(&select_id) {
                this.nested_scrolls.remove("provider-detail");
            }
            this.selected_provider = Some(select_id.clone());
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_start()
                .gap_3()
                .when(!enabled && !selected, |inner| {
                    inner
                        .opacity(0.6)
                        .group_hover(group.clone(), |style| style.opacity(1.))
                })
                .child(instance_icon(&row.driver, &row.instance, 20., 16., theme))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_sm()
                                        .line_height(dp(20.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(name),
                                )
                                .children(version.map(|version| {
                                    div()
                                        .flex_none()
                                        .max_w(dp(96.))
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_xs()
                                        .font_family(crate::prefs::mono_font())
                                        .text_color(theme.muted_foreground)
                                        .child(version)
                                })),
                        )
                        .child(
                            div()
                                .mt(dp(2.))
                                .flex()
                                .items_start()
                                .gap(dp(6.))
                                .text_xs()
                                .line_height(dp(18.))
                                .text_color(widgets::fade(theme.muted_foreground, 0.8))
                                .children(
                                    status_dot(key, theme).map(|dot| {
                                        div().flex().h(dp(17.4)).items_center().child(dot)
                                    }),
                                )
                                .child(div().min_w_0().line_clamp(2).text_ellipsis().child(
                                    match inline_detail {
                                        Some(detail) if needs_attention => {
                                            format!("{headline} · {detail}")
                                        }
                                        _ => headline,
                                    },
                                )),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .h(dp(20.))
                .gap_1()
                .children(source)
                .child(div().when(grok, |cell| cell.opacity(0.64)).child(switch)),
        )
        .into_any_element()
}

/// `buildProviderInstanceOverridePatch`: lets the project use a provider or not, or, with `None`,
/// leaves it to the machine.
fn allow_in_project(
    view: &mut SettingsView,
    id: &str,
    allowed: Option<bool>,
    cx: &mut Context<SettingsView>,
) {
    let change = |_: &SettingsView, _: ServerKey, own: &mut serde_json::Map<String, Value>| {
        let held = own.remove(INSTANCES);
        let mut instances = match held {
            Some(Value::Object(held)) => held,
            _ => serde_json::Map::new(),
        };
        match allowed {
            Some(allowed) => {
                instances.insert(id.to_owned(), json!({ "enabled": allowed }));
            }
            None => {
                instances.remove(id);
            }
        }
        if !instances.is_empty() {
            own.insert(INSTANCES.into(), instances.into());
        }
    };
    view.change_project(change, cx);
}

/// `ProjectOverrideInheritance` and the button that takes the project's own choice away.
fn project_source(
    view: &SettingsView,
    id: &str,
    own: bool,
    on_machine: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let word = |on: bool| {
        let word = if on {
            crate::i18n::meaning(0x6354_a335_c8a4_32c8, "On")
        } else {
            crate::i18n::meaning(0x90fc_5f40_ed8b_2f39, "Off")
        };
        word.to_owned()
    };
    let menu = SharedString::from(format!("provider-{id}-source"));
    let open = view.open_menu.as_ref() == Some(&menu);
    let hover = theme.accent;
    let mark = div()
        .id(menu.clone())
        .map(|mark| widgets::tabbed(mark, theme))
        .flex()
        .size(dp(20.))
        .items_center()
        .justify_center()
        .rounded(dp(6.))
        .cursor_pointer()
        .when(open, |mark| mark.bg(hover))
        .hover(move |style| style.bg(hover))
        .child(icon("layers", dp(12.), theme.primary))
        .when(!open, |mark| {
            let summary =
                crate::i18n::meaning(0xe141_c498_16ed_7a1f, "Overridden for this project");
            mark.tip(summary)
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.toggle_menu(menu.clone(), cx);
        }));
    let project = crate::i18n::meaning(0x4bdc_6635_3acf_e160, "Project");
    let device = crate::i18n::meaning(0x7362_e558_5220_163d, "Device");
    let layers = open.then(|| {
        let popup = crate::menu::popover(theme)
            .id("provider-source-popup")
            .w(dp(320.))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
            .child(
                div()
                    .px_3()
                    .py(dp(10.))
                    .child(layer(project, word(own), true, true, theme))
                    .child(layer(device, word(on_machine), false, true, theme)),
            );
        deferred(div().absolute().top(dp(24.)).right_0().child(popup)).with_priority(1)
    });
    let instance = id.to_owned();
    div()
        .flex()
        .items_center()
        .child(div().relative().child(mark).children(layers))
        .child(
            widgets::reset_button(SharedString::from(format!("provider-{id}-inherit")), theme)
                .tip(t("Reset to the device setting"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    allow_in_project(this, &instance, None, cx);
                })),
        )
        .into_any_element()
}

/// `ProviderInstanceIcon` (`size-5` box): a provider's mark, or its accent badge.
fn instance_icon(
    driver: &str,
    instance: &Value,
    box_size: f32,
    size: f32,
    theme: &Theme,
) -> AnyElement {
    let accent = instance["accentColor"].as_str().and_then(parse_hex);
    let name = instance_name(instance);
    div()
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(box_size))
        .child(crate::ui::driver_icon_in(
            driver,
            px(size),
            theme,
            theme.foreground.opacity(0.8),
        ))
        .children(accent.map(|accent| {
            div()
                .absolute()
                .right(dp(-2.))
                .bottom(dp(-2.))
                .flex()
                .items_center()
                .justify_center()
                .h(dp(12.))
                .min_w(dp(12.))
                .px(dp(2.))
                .rounded_full()
                .border_1()
                .border_color(theme.card)
                .bg(accent)
                .text_size(dp(7.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(accent_foreground(accent))
                .child(initials(&name))
        }))
        .into_any_element()
}

/// `providerInstanceInitials`: punctuation parts words, an apostrophe inside one does not, and a
/// single camel-case word parts at its humps.
pub fn initials(name: &str) -> String {
    use unicode_segmentation::UnicodeSegmentation as _;
    let words = |text: &str| -> Vec<String> {
        text.split_whitespace()
            .map(|word| word.trim_matches(['\'', '’']).to_owned())
            .filter(|word| !word.is_empty())
            .collect()
    };
    let parted: String = name
        .chars()
        .map(|c| {
            let symbol = matches!(c, '$' | '+' | '<' | '=' | '>' | '^' | '`' | '|' | '~');
            let mark = c.is_ascii_punctuation() && !symbol && c != '\''
                || matches!(c, '–' | '—' | '·' | '•' | '…' | '“' | '”' | '‘' | '«' | '»');
            if mark { ' ' } else { c }
        })
        .collect();
    let mut parts = words(&parted);
    if let [one] = parts.as_slice() {
        let mut humps = String::new();
        for c in one.chars() {
            if c.is_uppercase() && humps.ends_with(char::is_lowercase) {
                humps.push(' ');
            }
            humps.push(c);
        }
        parts = words(&humps);
    }
    match parts.as_slice() {
        [one] => one
            .graphemes(true)
            .take(2)
            .collect::<String>()
            .to_uppercase(),
        parts => (parts.iter().take(2))
            .filter_map(|word| word.graphemes(true).next())
            .map(str::to_uppercase)
            .collect(),
    }
}

pub fn parse_hex(text: &str) -> Option<Hsla> {
    let hex = text.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    u32::from_str_radix(hex, 16)
        .ok()
        .map(|rgb| gpui_kit::rgb(rgb).into())
}

/// Black or white text on an accent, whichever stands out more
/// (`providerAccentForegroundColor`).
pub fn accent_foreground(accent: Hsla) -> Hsla {
    let rgb = accent.to_rgb();
    let linear = |value: f32| {
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * linear(rgb.r) + 0.7152 * linear(rgb.g) + 0.0722 * linear(rgb.b);
    if (luminance + 0.05) / 0.05 >= 1.05 / (luminance + 0.05) {
        gpui_kit::black()
    } else {
        gpui_kit::white()
    }
}

/// A control of its own width beside the words, or as wide as the row under them.
fn fitted(width: f32, content: AnyElement) -> gpui_kit::Div {
    let place = div().flex().items_center();
    if widgets::is_narrow() {
        place.flex_1().min_w_0().child(content)
    } else {
        place.w(dp(width)).child(content)
    }
}

/// The flat section the editor stacks (`SettingsSection` inside `[data-provider-detail]`):
/// a heading, then rows divided edge to edge inside the group card, whose 1px border the
/// detail pane hides but keeps.
fn flat_section(heading: AnyElement, rows: Vec<AnyElement>, theme: &Theme) -> AnyElement {
    let divider = widgets::fade(theme.border, 0.5);
    div()
        .flex()
        .flex_col()
        .gap(dp(10.))
        .child(heading)
        .child(
            div()
                .flex()
                .flex_col()
                .p(px(1.))
                .children(rows.into_iter().enumerate().map(move |(index, row)| {
                    div()
                        .when(index > 0, |row| row.border_t_1().border_color(divider))
                        .child(row)
                })),
        )
        .into_any_element()
}

fn heading(title: impl Into<SharedString>, theme: &Theme) -> gpui_kit::Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .px_4()
        .min_h(dp(28.))
        .child(
            div()
                .text_base()
                .line_height(dp(24.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title.into()),
        )
}

/// `ProviderInstanceCard mode="editor"`.
fn editor(
    view: &mut SettingsView,
    row: &InstanceRow,
    live: Option<&ServerProvider>,
    environment: &str,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let id = row.id.clone();
    let instance = row.instance.clone();
    let driver = row.driver.clone();
    let known = meta(&driver).is_some();
    let enabled = instance_enabled(&instance);
    let key = status_key(live, enabled);
    let (headline, detail) = summary(live, enabled);
    let needs_attention = matches!(key, StatusKey::Warning | StatusKey::Error);
    let display = instance_name(&instance);
    let version = live.and_then(|live| version_label(live.version.as_deref()));
    let badge = meta(&driver).and_then(|meta| meta["badgeLabel"].as_str());

    // Header: icon, name; badge, version, reset / delete on the right.
    let mut actions = div().flex().flex_none().items_center().gap(dp(6.));
    if let Some(badge) = badge {
        actions = actions.child(widgets::badge(
            badge,
            theme.warning_foreground,
            widgets::fade(theme.warning, if theme.is_dark() { 0.16 } else { 0.08 }),
        ));
    }
    if let Some(version) = version {
        actions = actions.child(
            div()
                .text_xs()
                .font_family(crate::prefs::mono_font())
                .text_color(theme.muted_foreground)
                .child(version),
        );
    }
    if row.is_default && row.is_dirty {
        let driver = driver.clone();
        let instance = instance.clone();
        actions = actions.child(
            widgets::reset_button(SharedString::from(format!("provider-{id}-reset")), theme)
                .tip(t("Reset to default"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let turns_off =
                        instance_enabled(&instance) && !instance_enabled(&json!({ "driver": driver }));
                    let id = driver.clone();
                    this.confirm(
                        tr!("Reset the {provider} provider to its defaults?", provider = instance_name(&instance)),
                        [
                    t("Its saved settings, including any custom binary path, will be removed."),
                    if turns_off { t("It will also be turned off.") } else { "" },
                ]
                .join(" ")
                .trim_end()
                .to_owned(),
                        move |this, cx| {
                            mutate_instance(
                                this,
                                json!({ "operation": "remove", "instanceId": id }),
                                t("Could not reset provider instance"),
                                cx,
                            );
                        },
                        cx,
                    );
                })),
        );
    }
    if !row.is_default {
        let id = id.clone();
        let instance = instance.clone();
        let destructive = theme.destructive;
        actions = actions.child(
            div()
                .id(SharedString::from(format!("provider-{id}-delete")))
                .flex()
                .items_center()
                .justify_center()
                .size(dp(24.))
                .rounded(crate::theme::radius())
                .cursor_pointer()
                .hover(move |style| style.bg(widgets::fade(destructive, 0.1)))
                .child(icon("trash-2", dp(14.), theme.destructive))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let id = id.clone();
                    let instance = instance.clone();
                    this.confirm(
                        tr!(
                            "Remove the {provider} provider instance?",
                            provider = instance_name(&instance)
                        ),
                        t("Its saved settings, including any custom binary path, will be removed."),
                        move |this, cx| {
                            mutate_instance(
                                this,
                                json!({ "operation": "remove", "instanceId": id }),
                                t("Could not delete provider instance"),
                                cx,
                            );
                            if instance["driver"].as_str() == Some("acpRegistry")
                                && config_string(&instance["config"], "source").as_deref()
                                    != Some("local")
                                && let Some(agent) = config_string(&instance["config"], "agentId")
                            {
                                this.session.update(cx, |session, cx| {
                                    session.rpc(
                                        "server.uninstallAcpRegistryManagedBinary",
                                        json!({ "agentId": agent }),
                                        cx,
                                        |_, _, _| {},
                                    );
                                });
                            }
                        },
                        cx,
                    );
                })),
        );
    }
    let title = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .px_4()
        .min_h(dp(28.))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .text_base()
                .line_height(dp(24.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(instance_icon(&driver, &instance, 20., 16., theme))
                .child(display.clone()),
        )
        .child(actions)
        .into_any_element();

    // Status.
    let email = live
        .and_then(|live| auth_extra(live, "email").as_str())
        .map(str::trim)
        .filter(|email| !email.is_empty())
        .map(str::to_owned);
    let authenticated = enabled && live.is_some_and(|live| live.auth.status == "authenticated");
    let mut status = div().flex().flex_wrap().items_baseline().gap_x(dp(6.));
    if let (true, Some(email)) = (authenticated, email) {
        if needs_attention {
            status = status.children(status_dot(key, theme));
        }
        status = status.child(super::provider_setup::account_sentence(
            view,
            &format!("{id}-status"),
            &tr!(
                "Authenticated as {account}",
                account = super::provider_setup::ACCOUNT
            ),
            &email,
            theme,
            cx,
        ));
        if let Some(label) = live.and_then(auth_label) {
            status = status.child(format!("· {label}"));
        }
    } else {
        status = status
            .children(status_dot(key, theme))
            .child(headline.clone());
    }
    if let Some(detail) = detail.filter(|_| enabled) {
        status = status.child(div().min_w_0().child(format!("· {detail}")));
    }
    let status_row = Row::new(t("Status")).status(status).render(theme);

    // Display name with the accent colour picker.
    let accent = instance["accentColor"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let picker = super::color_picker::accent_button(
        view,
        &format!("provider-{id}-accent"),
        &display,
        &accent,
        {
            let id = id.clone();
            let instance = instance.clone();
            move |this, color, cx| {
                let next = with_field(
                    &instance,
                    "accentColor",
                    (!color.is_empty()).then(|| Value::from(color)),
                );
                persist_instance(this, &id, next, cx);
            }
        },
        theme,
        window,
        cx,
    );
    let name_field = view.wide_text_field(
        &format!("provider-{id}-display-name"),
        instance["displayName"].as_str().unwrap_or_default(),
        &driver_label(&driver),
        false,
        false,
        window,
        cx,
        {
            let id = id.clone();
            let instance = instance.clone();
            move |this, text, cx| {
                let trimmed = text.trim();
                let next = with_field(
                    &instance,
                    "displayName",
                    (!trimmed.is_empty()).then(|| Value::from(trimmed)),
                );
                persist_instance(this, &id, next, cx);
            }
        },
    );
    let display_row = Row::new(t("Display name"))
        .control(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(picker)
                .child(fitted(224., name_field))
                .when(widgets::is_narrow(), Styled::w_full),
        )
        .render(theme);
    let mut basics = vec![status_row, display_row];
    if READS_USAGE.contains(&driver.as_str()) {
        let allowed = instance["usageAccess"].as_str() == Some("allowed");
        let description = match driver.as_str() {
            "claudeAgent" => t(
                "Reads its session history, and its sign-in to match limits to your account and ask Anthropic for your reset credits.",
            ),
            "opencode" => {
                t("Reads its usage database, and its Go key to ask OpenCode for your Go limits.")
            }
            "antigravity" => {
                t("Reads its conversation history, and its sign-in to ask Google for your limits.")
            }
            "cursor" => {
                t("Asks Grok Build for your account's usage, using the API key you gave T3 Code.")
            }
            _ => t("Reads its session history."),
        };
        let switch = view.switch(
            &format!("provider-{id}-usage"),
            allowed,
            {
                let id = id.clone();
                let instance = instance.clone();
                move |this, cx| {
                    let next = with_field(
                        &instance,
                        "usageAccess",
                        Some(Value::from(if allowed { "denied" } else { "allowed" })),
                    );
                    persist_instance(this, &id, next, cx);
                }
            },
            theme,
            cx,
        );
        basics.push(
            Row::new(t("Usage access"))
                .description(description)
                .control(switch)
                .render(theme),
        );
    }
    let mut sections = vec![flat_section(title, basics, theme)];

    // Setup.
    let mut setup_rows = super::provider_setup::rows(
        view,
        &id,
        &driver,
        &instance,
        live,
        enabled,
        environment,
        theme,
        window,
        cx,
    );
    if let Some(fields) = meta(&driver).and_then(|meta| meta["environmentFields"].as_array()) {
        for field in fields {
            setup_rows.push(environment_field_row(
                view, &id, &instance, field, theme, window, cx,
            ));
        }
    }
    let read_only = view.session.read(cx).grants.deny("providers:manage");
    if !setup_rows.is_empty() && !read_only {
        sections.push(flat_section(
            heading(t("Setup"), theme).into_any_element(),
            setup_rows,
            theme,
        ));
    }

    // Runtime.
    let local_acp = driver == "acpRegistry"
        && config_string(&instance["config"], "source").as_deref() == Some("local");
    let fields: Vec<Value> = meta(&driver)
        .and_then(|meta| {
            meta[if local_acp { "localFields" } else { "fields" }]
                .as_array()
                .cloned()
        })
        .unwrap_or_default();
    if !known {
        let description = tr!(
            "This instance uses {}, which is not available in this build. Its configuration is preserved.",
            _ = driver
        );
        sections.push(flat_section(
            heading(t("Runtime"), theme).into_any_element(),
            vec![
                Row::new(t("Driver"))
                    .description(
                        live.filter(|_| driver == "grok")
                            .and_then(|live| extra(live, "unavailableReason").as_str())
                            .map(str::to_owned)
                            .unwrap_or(description),
                    )
                    .render(theme),
            ],
            theme,
        ));
    } else if !fields.is_empty() {
        let rows = fields
            .iter()
            .map(|field| runtime_field_row(view, &id, &instance, field, theme, window, cx))
            .collect();
        sections.push(flat_section(
            heading(t("Runtime"), theme).into_any_element(),
            rows,
            theme,
        ));
    }

    // Environment variables.
    let field_names: Vec<String> = meta(&driver)
        .and_then(|meta| meta["environmentFields"].as_array())
        .map(|fields| {
            fields
                .iter()
                .filter_map(|field| field["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    sections.push(flat_section(
        heading(t("Environment"), theme).into_any_element(),
        vec![super::provider_models::environment_row(
            view,
            &id,
            &instance,
            &field_names,
            theme,
            window,
            cx,
        )],
        theme,
    ));

    // Models.
    if known {
        sections.push(flat_section(
            heading(t("Models"), theme).into_any_element(),
            vec![super::provider_models::models(
                view, &id, &driver, &instance, live, theme, window, cx,
            )],
            theme,
        ));
    }

    let sections = sections.into_iter().enumerate();
    let sections = sections
        .map(|(index, section)| area(("provider-block", index), section, read_only, index > 0));
    div()
        .flex()
        .flex_col()
        .gap_6()
        .py_4()
        .children(sections)
        .into_any_element()
}

/// A driver's runtime fields (`deriveProviderSettingsFields` with no saved value).
pub fn fields_of(driver: &str) -> Vec<Value> {
    meta(driver)
        .and_then(|meta| meta["fields"].as_array().cloned())
        .unwrap_or_default()
}

fn runtime_field_row(
    view: &mut SettingsView,
    id: &str,
    instance: &Value,
    field: &Value,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let save = {
        let id = id.to_owned();
        let instance = instance.clone();
        move |this: &mut SettingsView, config: Value, cx: &mut Context<SettingsView>| {
            let empty = config.as_object().is_none_or(serde_json::Map::is_empty);
            let next = with_field(&instance, "config", (!empty).then_some(config));
            persist_instance(this, &id, next, cx);
        }
    };
    field_row(
        view,
        &format!("provider-{id}"),
        &instance["config"],
        field,
        true,
        save,
        theme,
        window,
        cx,
    )
}

/// `ProviderSettingsFieldRow variant="settings"`: one config field; `on_change` gets the whole
/// next config (`nextProviderConfigWithFieldValue`).
#[allow(clippy::too_many_arguments)]
pub fn field_row(
    view: &mut SettingsView,
    prefix: &str,
    config: &Value,
    field: &Value,
    provider: bool,
    on_change: impl Fn(&mut SettingsView, Value, &mut Context<SettingsView>) + Clone + 'static,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let key = field["key"].as_str().unwrap_or_default().to_owned();
    let label = shown(field["label"].as_str().unwrap_or_default());
    let config = config.clone();
    let save = {
        let config = config.clone();
        let key = key.clone();
        let clear_empty = field["clearWhenEmpty"].as_str() != Some("persist");
        move |this: &mut SettingsView, value: Value, cx: &mut Context<SettingsView>| {
            let mut next = if config.is_object() {
                config.clone()
            } else {
                json!({})
            };
            if let Some(map) = next.as_object_mut() {
                if clear_empty && value.as_str() == Some("") {
                    map.remove(&key);
                } else {
                    map.insert(key.clone(), value);
                }
            }
            on_change(this, next, cx);
        }
    };
    let control = match field["control"].as_str().unwrap_or("text") {
        "switch" => {
            let default = field["defaultBooleanValue"].as_bool().unwrap_or(false);
            let checked = config[&key].as_bool().unwrap_or(default);
            view.switch(
                &format!("{prefix}-{key}"),
                checked,
                move |this, cx| save(this, Value::Bool(!checked), cx),
                theme,
                cx,
            )
        }
        "select" => {
            let options: Vec<super::Choice> = field["options"]
                .as_array()
                .map(|options| {
                    options
                        .iter()
                        .map(|option| {
                            super::Choice::new(
                                option["value"].clone(),
                                shown(option["label"].as_str().unwrap_or_default()),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let current = config
                .get(&key)
                .cloned()
                .filter(|value| !value.is_null())
                .or_else(|| options.first().map(|choice| choice.value.clone()))
                .unwrap_or(Value::Null);
            div()
                .when(widgets::is_narrow(), Styled::w_full)
                .child(view.select(
                    &format!("{prefix}-{key}"),
                    &current,
                    options,
                    224.,
                    theme,
                    cx,
                    move |this, value, cx| save(this, value, cx),
                ))
                .into_any_element()
        }
        control => {
            let secret = field["secret"].as_bool() == Some(true) || control == "password";
            let value = config[&key].as_str().unwrap_or_default().to_owned();
            let configured = secret && !value.is_empty();
            let placeholder = match (secret, provider) {
                (true, false) if configured => t("Stored secret, enter a new value to replace"),
                (true, false) => t("Not set"),
                _ if configured => t("Saved"),
                _ => field["placeholder"].as_str().unwrap_or_default(),
            };
            let clear = (configured && !provider).then(|| {
                let save = save.clone();
                clear_button(format!("{prefix}-{key}-clear"), theme)
                    .on_click(cx.listener(move |this, _, _, cx| save(this, Value::from(""), cx)))
            });
            let input = view.wide_text_field(
                &format!("{prefix}-{key}"),
                if secret { "" } else { &value },
                placeholder,
                secret,
                false,
                window,
                cx,
                move |this, text, cx| {
                    if secret && text.is_empty() {
                        return;
                    }
                    save(this, Value::from(text.trim()), cx);
                },
            );
            let place = div().flex().items_center().gap_2();
            let place = if widgets::is_narrow() {
                place.w_full()
            } else {
                place.w(dp(if secret && !provider { 320. } else { 224. }))
            };
            place.child(input).children(clear).into_any_element()
        }
    };
    let mut row = Row::new(label).control(control);
    if let Some(description) = field["description"].as_str() {
        row = row.description(shown(description));
    }
    row.render(theme)
}

/// Forgets a stored secret.
fn clear_button(id: String, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    let destructive = theme.destructive;
    div()
        .id(SharedString::from(id))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(28.))
        .rounded(crate::theme::radius())
        .cursor_pointer()
        .hover(move |style| style.bg(widgets::fade(destructive, 0.1)))
        .child(icon("x", dp(14.), destructive))
}

/// `ProviderEnvironmentFieldRow`: a dedicated environment variable (an API key).
fn environment_field_row(
    view: &mut SettingsView,
    id: &str,
    instance: &Value,
    field: &Value,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let name = field["name"].as_str().unwrap_or_default().to_owned();
    let current = instance["environment"]
        .as_array()
        .and_then(|variables| {
            variables
                .iter()
                .find(|variable| variable["name"].as_str() == Some(name.as_str()))
        })
        .cloned();
    let sensitive = field["sensitive"].as_bool() == Some(true);
    let configured = current.is_some();
    let placeholder = if configured && sensitive {
        t("Saved").to_owned()
    } else {
        field["placeholder"].as_str().unwrap_or_default().to_owned()
    };
    let save = {
        let id = id.to_owned();
        let instance = instance.clone();
        let name = name.clone();
        move |this: &mut SettingsView, value: Option<String>, cx: &mut Context<SettingsView>| {
            let mut variables: Vec<Value> = instance["environment"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|variable| variable["name"].as_str() != Some(name.as_str()))
                .collect();
            if let Some(value) = value {
                variables.push(json!({ "name": name, "value": value, "sensitive": sensitive }));
            }
            let next = with_field(
                &instance,
                "environment",
                (!variables.is_empty()).then_some(Value::Array(variables)),
            );
            persist_instance(this, &id, next, cx);
        }
    };
    let input = view.wide_text_field(
        &format!("provider-{id}-env-{name}"),
        if sensitive {
            ""
        } else {
            current
                .as_ref()
                .and_then(|variable| variable["value"].as_str())
                .unwrap_or_default()
        },
        &placeholder,
        sensitive,
        false,
        window,
        cx,
        {
            let save = save.clone();
            move |this, text, cx| {
                let text = text.trim().to_owned();
                if text.is_empty() {
                    return;
                }
                save(this, Some(text), cx);
            }
        },
    );
    let clear = configured.then(|| {
        clear_button(format!("provider-{id}-env-{name}-clear"), theme)
            .on_click(cx.listener(move |this, _, _, cx| save(this, None, cx)))
    });
    let control = div().flex().items_center().gap_2();
    let control = if widgets::is_narrow() {
        control.w_full()
    } else {
        control.w(dp(224.))
    };
    let mut row = Row::new(shown(field["label"].as_str().unwrap_or_default()))
        .control(control.child(input).children(clear));
    if let Some(description) = field["description"].as_str() {
        row = row.description(shown(description).replace('`', ""));
    }
    row.render(theme)
}

/// The first snapshot of a `provider.*.subscribe` stream, loaded once per instance.
pub fn subscription<'a>(
    view: &'a mut SettingsView,
    method: &'static str,
    id: &str,
    cx: &mut Context<SettingsView>,
) -> Option<&'a Load> {
    let key = format!("{method}:{id}");
    view.load_stream(&key, method, json!({ "instanceId": id }), cx);
    view.loaded(&key)
}

/// Floating panel under an anchor (`PopoverPopup`), closed by a click outside.
pub fn popover(
    id: impl Into<SharedString>,
    top: f32,
    align_end: bool,
    content: impl IntoElement,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let id = id.into();
    deferred(
        div()
            .absolute()
            .top(px(top))
            .when(align_end, Styled::right_0)
            .when(!align_end, Styled::left_0)
            .child(
                crate::menu::popover(theme)
                    .id(id)
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                    .child(content),
            ),
    )
    .with_priority(1)
    .into_any_element()
}
