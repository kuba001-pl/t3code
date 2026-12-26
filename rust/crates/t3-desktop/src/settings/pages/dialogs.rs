//! The smaller settings dialogs, by kind: `AddUsageLimitSourceDialog`, `TextGeneratorWizard`
//! and `TextGeneratorModelsDialog`.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::{Value, json};

use super::wizard;
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::ui::icon;

pub fn render(
    kind: &str,
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    match kind {
        "usage-source:cliproxy" => Some(usage_source(view, false, theme, window, cx)),
        "usage-source:http" => Some(usage_source(view, true, theme, window, cx)),
        "text-generator" => Some(generator_wizard(view, theme, window, cx)),
        "text-generator-models" => generator_models(view, theme, window, cx),
        "device-host-ssh" => Some(super::device_host_editor::ssh(view, theme, window, cx)),
        "device-host-eas" => Some(super::device_host_editor::eas(view, theme, window, cx)),
        "mcp-in-another-app" => Some(another_app(view, theme, cx)),
        "create-pairing-link" => Some(super::pairing_link::render(view, theme, window, cx)),
        "scheduled-editor" => Some(super::scheduled_editor::render(view, theme, window, cx)),
        "scheduled-deliveries" => {
            Some(super::scheduled_deliveries::render(view, theme, window, cx))
        }
        super::project::FOLDER_DIALOG => super::project::folder_dialog(view, theme, window, cx),
        super::project::ICON_DIALOG => Some(super::project::icon_dialog(view, theme, window, cx)),
        "add-environment" => Some(super::environments::add_dialog(view, theme, window, cx)),
        "link-environments" => super::links::dialog(view, theme, window, cx),
        super::mcp_server::DIALOG => Some(super::mcp_server::render(view, theme, window, cx)),
        super::voice::CLOUD_DIALOG => super::voice::cloud_dialog(view, theme, window, cx),
        super::own_server::DIALOG => Some(super::own_server::dialog(view, theme, window, cx)),
        "rename-environment" => Some(super::environments::rename_dialog(view, theme, window, cx)),
        _ => None,
    }
}

/// `UseInAnotherAppDialog` where the build has no T3 Connect.
fn another_app(view: &SettingsView, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    let session = view.session.read(cx);
    let label = session.machine(session.key).saved.label.clone();
    let title = format!("{} · {label}", t("Use T3 Code in another app (MCP)"));
    let message = div()
        .text_size(dp(16.))
        .line_height(dp(24.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(t("T3 Connect is not available in this build."));
    let content = vec![
        wizard::header(&title, None, None, theme),
        wizard::panel("another-app", message, theme),
    ];
    wizard::card("another-app", 576., content, theme, cx)
}

pub(super) fn text(view: &SettingsView, key: &str) -> String {
    view.scratch
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

pub(super) fn put(view: &mut SettingsView, key: &str, value: impl Into<Value>) {
    view.scratch.insert(key.to_owned(), value.into());
}

/// `Label` over its control (`grid gap-1.5`).
pub(super) fn labeled(label: &str, control: AnyElement, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(dp(6.))
        .child(
            div()
                .text_sm()
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(label.to_owned()),
        )
        .child(control)
        .into_any_element()
}

/// An `Input` bound to a scratch key; `SecretInput` when `masked`.
#[allow(clippy::too_many_arguments)]
fn framed_input(
    view: &mut SettingsView,
    key: &str,
    placeholder: &str,
    masked: bool,
    disabled: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> gpui_kit::Div {
    let fresh = !view.inputs.contains_key(key);
    let value = text(view, key);
    let scratch_key = key.to_owned();
    let field = view.bare_text_field(
        key,
        &value,
        placeholder,
        window,
        cx,
        move |this, next, cx| {
            put(this, &scratch_key, next);
            this.scratch.remove("dialog-error");
            cx.notify();
        },
    );
    if fresh
        && masked
        && let Some(state) = view.inputs.get(key).cloned()
    {
        state.update(cx, |state, cx| state.set_masked(true, window, cx));
    }
    let focused = view.inputs.get(key).is_some_and(|state| {
        gpui_kit::Focusable::focus_handle(state.read(cx), cx).is_focused(window)
    });
    widgets::field(theme, None)
        .w_full()
        .when(disabled, |field| field.opacity(0.64))
        // `has-focus-visible:border-ring ring-[3px] ring-inset ring-ring/24`.
        .when(focused, |field| widgets::focus_ring(field, theme))
        .child(div().flex_1().min_w_0().child(field))
}

/// `Input` at its default size (32px).
#[allow(clippy::too_many_arguments)]
pub(super) fn input(
    view: &mut SettingsView,
    key: &str,
    placeholder: &str,
    masked: bool,
    disabled: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    framed_input(view, key, placeholder, masked, disabled, theme, window, cx)
        .h(dp(32.))
        .px(dp(11.))
        .into_any_element()
}

/// [`input`] at `size="sm"` (28px).
#[allow(clippy::too_many_arguments)]
pub(super) fn small_input(
    view: &mut SettingsView,
    key: &str,
    placeholder: &str,
    masked: bool,
    disabled: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    framed_input(view, key, placeholder, masked, disabled, theme, window, cx).into_any_element()
}

/// `Button` (default size, 32px), outline or primary.
pub(super) fn button(
    id: &str,
    label: &str,
    primary: bool,
    disabled: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    if primary {
        wizard::primary_button(id.to_owned(), label.to_owned(), disabled, theme)
            .h(dp(32.))
            .px(dp(11.))
    } else {
        widgets::outline_button(
            SharedString::from(id.to_owned()),
            None,
            label.to_owned(),
            false,
            theme,
        )
        .h(dp(32.))
        .px(dp(11.))
        .when(disabled, |button| button.opacity(0.64))
    }
}

/// `DialogPanel` under a header and over a bare footer: `p-6 pt-1 pb-1`.
fn dialog_panel(content: impl IntoElement) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_4()
        .px_6()
        .pt_1()
        .pb_1()
        .child(content)
        .into_any_element()
}

fn description(text: String) -> AnyElement {
    div().child(text).into_any_element()
}

fn parse_http_url(url: &str) -> Option<url::Url> {
    url::Url::parse(url)
        .ok()
        .filter(|parsed| matches!(parsed.scheme(), "http" | "https"))
}

/// `sourceIdFromUrl`.
fn source_id(url: &str, sources: &serde_json::Map<String, Value>, kind: &str) -> String {
    if let Some((id, _)) = sources
        .iter()
        .find(|(_, source)| source["kind"] == kind && source["url"] == url)
    {
        return id.clone();
    }
    let host = url::Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed.host_str().map(|host| match parsed.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            })
        })
        .unwrap_or_else(|| url.to_owned());
    let mut slug = String::new();
    for ch in host.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' {
            slug.push(ch);
        } else if !slug.ends_with('-') || slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let base = format!("{kind}-{}", if slug.is_empty() { "source" } else { slug });
    let mut id = base.clone();
    let mut suffix = 2;
    while sources.contains_key(&id) {
        id = format!("{base}-{suffix}");
        suffix += 1;
    }
    id
}

fn usage_source(
    view: &mut SettingsView,
    http: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let kind = if http { "http" } else { "cliproxy" };
    let environment = view.session.read(cx).environment_label().to_owned();
    let url = text(view, "dialog-url").trim().to_owned();
    let key = text(view, "dialog-key").trim().to_owned();
    let can_save = if http {
        parse_http_url(&url)
            .is_some_and(|parsed| parsed.username().is_empty() && parsed.password().is_none())
    } else {
        !url.is_empty() && !key.is_empty()
    };
    let url_field = input(
        view,
        "dialog-url",
        "https://hub.example.ts.net:8318",
        false,
        false,
        theme,
        window,
        cx,
    );
    let key_field = input(
        view,
        "dialog-key",
        t("Not set"),
        true,
        false,
        theme,
        window,
        cx,
    );
    let label_field = input(
        view,
        "dialog-label",
        t("Defaults to the hub's host name"),
        false,
        false,
        theme,
        window,
        cx,
    );
    let save = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
        let settings = this.session.read(cx).server_settings.clone();
        let sources = settings["usageLimitSources"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let url = text(this, "dialog-url").trim().to_owned();
        let id = source_id(&url, &sources, kind);
        let mut entry = serde_json::Map::new();
        entry.insert("kind".into(), Value::from(kind));
        let label = text(this, "dialog-label").trim().to_owned();
        if !label.is_empty() {
            entry.insert("label".into(), Value::from(label));
        }
        entry.insert("url".into(), Value::from(url));
        entry.insert(
            "managementKey".into(),
            Value::from(text(this, "dialog-key").trim()),
        );
        entry.insert("enabled".into(), Value::Bool(true));
        this.update_machines(json!({ "usageLimitSources": { id: entry } }), cx);
        wizard::close(this, cx);
    };
    let header = wizard::header(
        if http {
            t("Add an HTTP quota source")
        } else {
            t("Add a CLIProxyAPI hub")
        },
        Some(description(if http {
            tr!("Read quotas from an endpoint on {}.", _ = environment)
        } else {
            tr!(
                "Show the quota of every Codex, Claude, and Grok account the hub pools, next to the providers on {}. The key stays on that server.",
                _ = environment
            )
        })),
        None,
        theme,
    );
    let panel = dialog_panel(
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(labeled(
                if http {
                    t("Endpoint URL")
                } else {
                    t("Hub URL")
                },
                url_field,
                theme,
            ))
            .child(labeled(
                if http {
                    t("Bearer token (optional)")
                } else {
                    t("Management key")
                },
                key_field,
                theme,
            ))
            .child(labeled(t("Label (optional)"), label_field, theme)),
    );
    let footer = wizard::footer(vec![
        button("usage-source-cancel", t("Cancel"), false, false, theme)
            .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
            .into_any_element(),
        button(
            "usage-source-save",
            if http { t("Add source") } else { t("Add hub") },
            true,
            !can_save,
            theme,
        )
        .when(can_save, |button| {
            button.on_click(cx.listener(move |this, _, _, cx| save(this, cx)))
        })
        .into_any_element(),
    ]);
    wizard::card(
        "usage-source-dialog",
        448.,
        vec![header, panel, footer],
        theme,
        cx,
    )
}

/// `TEXT_GENERATOR_PRESETS`: id, label, kind, base URL.
pub const PRESETS: [(&str, &str, &str, &str); 4] = [
    (
        "openai",
        "OpenAI",
        "openaiCompatible",
        "https://api.openai.com/v1",
    ),
    (
        "openrouter",
        "OpenRouter",
        "openaiCompatible",
        "https://openrouter.ai/api/v1",
    ),
    (
        "anthropic",
        "Anthropic",
        "anthropic",
        "https://api.anthropic.com/v1",
    ),
    (
        "custom",
        "Custom (OpenAI-compatible)",
        "openaiCompatible",
        "",
    ),
];

/// `textGeneratorDisplayName`.
pub fn generator_name(config: &Value) -> String {
    if let Some(label) = config["label"].as_str().filter(|label| !label.is_empty()) {
        return label.to_owned();
    }
    let base_url = config["baseUrl"].as_str().unwrap_or_default();
    let kind = config["kind"].as_str().unwrap_or_default();
    if let Some((_, label, _, _)) = PRESETS
        .iter()
        .find(|(_, _, preset_kind, url)| *url == base_url && *preset_kind == kind)
    {
        return t(label).to_owned();
    }
    url::Url::parse(base_url)
        .ok()
        .and_then(|url| {
            url.host_str().map(|host| match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            })
        })
        .unwrap_or_else(|| base_url.to_owned())
}

/// `textGeneratorBrand`.
pub fn generator_brand(kind: &str, base_url: &str) -> &'static str {
    if kind == "anthropic" {
        return "anthropic";
    }
    let url = url::Url::parse(base_url).ok();
    let host = url
        .as_ref()
        .and_then(|url| url.host_str())
        .unwrap_or_default()
        .to_owned();
    if host == "openrouter.ai" || host.ends_with(".openrouter.ai") {
        return "openrouter";
    }
    if host == "api.openai.com" {
        return "openai";
    }
    if url.as_ref().and_then(url::Url::port) == Some(11434) || host.contains("ollama") {
        return "ollama";
    }
    "openaiCompatible"
}

/// `ProviderInstanceIcon` for a text generator brand's mark (`size-5`).
pub fn brand_mark(brand: &str, theme: &Theme) -> Option<AnyElement> {
    match brand {
        "openai" => Some(crate::ui::driver_icon("openai", dp(20.), theme)),
        "anthropic" | "openrouter" | "ollama" => {
            Some(icon(&format!("brand-{brand}"), dp(20.), theme.foreground).into_any_element())
        }
        _ => None,
    }
}

/// `nextTextGeneratorId`.
fn next_generator_id(base: &str, view: &SettingsView, cx: &Context<SettingsView>) -> String {
    let session = view.session.read(cx);
    let settings = &session.server_settings;
    let taken = |id: &str| {
        settings["providerInstances"].get(id).is_some()
            || settings["textGenerators"].get(id).is_some()
            || session
                .providers
                .iter()
                .any(|provider| provider.instance_id == id)
            || super::providers::DRIVERS.contains(&id)
    };
    let mut id = base.to_owned();
    let mut suffix = 2;
    while taken(&id) {
        id = format!("{base}-{suffix}");
        suffix += 1;
    }
    id
}

const TASKS: [(&str, &str); 3] = [
    (
        "textGenerationModelSelection",
        "Thread titles and other generated text",
    ),
    (
        "sourceControlWriterModelSelection",
        "Commit messages, pull requests, and branch names",
    ),
    (
        "speechPostProcessingModelSelection",
        "Voice transcript cleanup",
    ),
];

/// The generator being edited (`dialog-generator`), if any, and its saved config.
fn editing(view: &SettingsView, cx: &Context<SettingsView>) -> Option<(String, Value)> {
    let id = view.scratch.get("dialog-generator")?.as_str()?.to_owned();
    let config = view.session.read(cx).server_settings["textGenerators"]
        .get(&id)
        .cloned()
        .unwrap_or(Value::Null);
    Some((id, config))
}

fn generator_wizard(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let existing = editing(view, cx);
    let existing_config = existing
        .as_ref()
        .map(|(_, config)| config.clone())
        .filter(Value::is_object);
    if !view.scratch.contains_key("dialog-init") {
        put(view, "dialog-init", true);
        let base = existing_config
            .as_ref()
            .and_then(|config| config["baseUrl"].as_str())
            .unwrap_or(PRESETS[0].3)
            .to_owned();
        put(view, "dialog-baseurl", base);
        if let Some(label) = existing_config
            .as_ref()
            .and_then(|config| config["label"].as_str())
        {
            put(view, "dialog-name", label.to_owned());
        }
        if let Some((id, _)) = &existing {
            put(view, "dialog-saved-id", id.clone());
        }
    }
    let step = view
        .scratch
        .get("dialog-step")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let preset_index = view
        .scratch
        .get("dialog-preset")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let preset = PRESETS[preset_index];
    let checking = view.scratch.contains_key("dialog-checking");
    let settings = view.session.read(cx).server_settings.clone();
    let saved_id = view
        .scratch
        .get("dialog-saved-id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let removed = saved_id
        .as_ref()
        .is_some_and(|id| settings["textGenerators"].get(id).is_none());

    let stored_key = existing_config
        .as_ref()
        .and_then(|config| config["apiKey"].as_str())
        .unwrap_or_default()
        .to_owned();
    let kind = existing_config
        .as_ref()
        .and_then(|config| config["kind"].as_str())
        .unwrap_or(preset.2)
        .to_owned();
    let key_draft = text(view, "dialog-key").trim().to_owned();
    let api_key = if key_draft.is_empty() {
        stored_key.clone()
    } else {
        key_draft
    };
    let base_url = text(view, "dialog-baseurl").trim().to_owned();
    let label = text(view, "dialog-name").trim().to_owned();
    let mut config = json!({
        "kind": kind,
        "baseUrl": base_url,
        "apiKey": api_key,
        "enabled": existing_config.as_ref().and_then(|config| config["enabled"].as_bool()).unwrap_or(true),
    });
    if !label.is_empty() {
        config["label"] = Value::from(label);
    }
    let config_valid = parse_http_url(&base_url).is_some();
    let key_required = existing_config.is_none() && preset.0 != "custom";
    let show_base_url = match &existing_config {
        None => preset.0 == "custom",
        Some(config) => !matches!(
            generator_brand(
                config["kind"].as_str().unwrap_or_default(),
                config["baseUrl"].as_str().unwrap_or_default()
            ),
            "openai" | "anthropic" | "openrouter"
        ),
    };
    let can_connect = config_valid && (!key_required || !api_key.is_empty());
    let name = if config_valid {
        generator_name(&config)
    } else {
        preset.1.to_owned()
    };

    let title = match &existing_config {
        Some(config) => tr!("Edit {name}", name = generator_name(config)),
        None => t("Add a text generator").to_owned(),
    };
    let on_step: wizard::OnStep = std::rc::Rc::new(|this, index, cx| {
        let current = this
            .scratch
            .get("dialog-step")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        if index <= current {
            put(this, "dialog-step", index as u64);
            cx.notify();
        }
    });
    let header = wizard::header(
        &title,
        Some(description(
            t("Writes thread titles, commit messages, and other short text without starting a coding agent. Your API key is stored on this environment.").to_owned(),
        )),
        Some(wizard::steps(
            "text-generator",
            &[crate::i18n::meaning(0x5469_6ff0_d5fe_1b8e, "Connect"), t("Use it")],
            step,
            Some(on_step),
            theme,
            cx,
        )),
        theme,
    );

    let body: AnyElement = if step == 0 {
        let mut form = div().flex().flex_col().gap_4();
        if existing_config.is_none() {
            let options = PRESETS.iter().enumerate().map(|(index, candidate)| {
                let selected = index == preset_index;
                let hover = widgets::fade(theme.accent, 0.5);
                let foreground = theme.foreground;
                let mark = if candidate.0 == "custom" {
                    icon("server", dp(20.), theme.foreground).into_any_element()
                } else {
                    brand_mark(candidate.0, theme).unwrap_or_else(|| div().into_any_element())
                };
                div()
                    .id(SharedString::from(format!(
                        "text-generator-preset-{}",
                        candidate.0
                    )))
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_3()
                    .rounded(dp(8.))
                    .border_1()
                    .text_sm()
                    .line_height(dp(20.))
                    .map(|option| {
                        if selected {
                            option
                                .border_color(theme.primary)
                                .bg(widgets::fade(theme.primary, 0.05))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                        } else {
                            option
                                .border_color(theme.border)
                                .bg(theme.background)
                                .text_color(theme.muted_foreground)
                                .hover(move |style| style.bg(hover).text_color(foreground))
                        }
                    })
                    .when(!checking, |option| {
                        option
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                put(this, "dialog-preset", index as u64);
                                put(this, "dialog-baseurl", PRESETS[index].3);
                                this.inputs.remove("dialog-baseurl");
                                this.scratch.remove("dialog-error");
                                cx.notify();
                            }))
                    })
                    .child(mark)
                    .child(if candidate.0 == "custom" {
                        crate::i18n::meaning(0x7d8f_fe28_5915_5d11, "Custom").to_owned()
                    } else {
                        candidate.1.to_owned()
                    })
            });
            form = form.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(dp(6.))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(t("Service")),
                    )
                    .child(div().flex().gap_2().children(options)),
            );
        }
        if show_base_url {
            let field = input(
                view,
                "dialog-baseurl",
                "http://localhost:11434/v1",
                false,
                checking,
                theme,
                window,
                cx,
            );
            form = form.child(labeled(t("Base URL"), field, theme));
        }
        let key_field = input(
            view,
            "dialog-key",
            if stored_key.is_empty() {
                t("Not set")
            } else {
                t("Stored secret, enter a new value to replace")
            },
            true,
            checking,
            theme,
            window,
            cx,
        );
        form = form.child(labeled(
            if key_required {
                t("API key")
            } else {
                t("API key (optional)")
            },
            key_field,
            theme,
        ));
        let name_placeholder = match &existing_config {
            Some(config) => generator_name(config),
            None if preset.0 == "custom" => t("e.g. My local model").to_owned(),
            None => preset.1.to_owned(),
        };
        let name_field = input(
            view,
            "dialog-name",
            &name_placeholder,
            false,
            checking,
            theme,
            window,
            cx,
        );
        form = form.child(labeled(t("Name (optional)"), name_field, theme));
        let alert = |message: String| {
            div()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.error_foreground)
                .child(message)
        };
        if removed {
            form = form.child(alert(t("This text generator no longer exists.").to_owned()));
        }
        if let Some(error) = view.scratch.get("dialog-error").and_then(Value::as_str) {
            form = form.child(alert(error.to_owned()));
        }
        form.into_any_element()
    } else {
        let count = view
            .scratch
            .get("dialog-count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut rows = div().flex().flex_col().gap_4();
        for (key, label) in TASKS {
            rows = rows.child(task_picker(view, key, t(label), &settings, theme, cx));
        }
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.muted_foreground)
                    .child(tr!(
                "{name} is connected and lists {count} models. Switch any of these to it, or keep what they use now.",
                name,
                count
            )),
            )
            .child(rows)
            .into_any_element()
    };

    let connect = {
        let config = config.clone();
        move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
            if this.scratch.contains_key("dialog-checking") {
                return;
            }
            let saved = this
                .scratch
                .get("dialog-saved-id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let id = saved
                .clone()
                .unwrap_or_else(|| next_generator_id(PRESETS[preset_index].0, this, cx));
            put(this, "dialog-checking", true);
            this.scratch.remove("dialog-error");
            let weak = cx.entity().downgrade();
            let config = config.clone();
            this.session.update(cx, |session, cx| {
                session.rpc(
                    "server.listTextGeneratorModels",
                    json!({ "id": id, "config": config }),
                    cx,
                    move |_, result, cx| {
                        cx.defer(move |cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.scratch.remove("dialog-checking");
                                if wizard::kind(this).as_deref() != Some("text-generator") {
                                    return;
                                }
                                match result {
                                    Err(error) => {
                                        put(this, "dialog-error", error);
                                    }
                                    Ok(value) => {
                                        let latest = &this.session.read(cx).server_settings;
                                        if saved.is_some()
                                            && latest["textGenerators"].get(&id).is_none()
                                        {
                                            cx.notify();
                                            return;
                                        }
                                        let accepts_updates =
                                            this.capability("textGeneratorUpdates", cx);
                                        let entry = if saved.is_some() && accepts_updates {
                                            json!({ "update": config })
                                        } else {
                                            config
                                        };
                                        this.update_machines(
                                            json!({ "textGenerators": { id.clone(): entry } }),
                                            cx,
                                        );
                                        this.data.retain(|key, _| {
                                            !key.starts_with(&format!("text-generator-models:{id}"))
                                        });
                                        put(this, "dialog-saved-id", id);
                                        put(
                                            this,
                                            "dialog-count",
                                            value["models"].as_array().map_or(0, Vec::len) as u64,
                                        );
                                        put(this, "dialog-step", 1u64);
                                    }
                                }
                                cx.notify();
                            });
                        });
                    },
                );
            });
            cx.notify();
        }
    };
    let enabled = can_connect && !checking && !removed;
    let mut leading = div();
    if step > 0 {
        leading = leading.child(
            wizard::muted_button("text-generator-back", t("Back"), theme)
                .h(dp(32.))
                .px(dp(11.))
                .text_color(theme.foreground)
                .on_click(cx.listener(|this, _, _, cx| {
                    put(this, "dialog-step", 0u64);
                    cx.notify();
                })),
        );
    }
    let buttons: Vec<AnyElement> = if step == 0 {
        vec![
            button("text-generator-cancel", t("Cancel"), false, false, theme)
                .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
                .into_any_element(),
            button(
                "text-generator-connect",
                if checking {
                    t("Connecting")
                } else if existing_config.is_some() {
                    t("Save and continue")
                } else {
                    crate::i18n::meaning(0x5469_6ff0_d5fe_1b8e, "Connect")
                },
                true,
                !enabled,
                theme,
            )
            .when(checking, |button| {
                button.child(icon("loader-circle", dp(16.), theme.primary_foreground))
            })
            .when(enabled, |button| {
                button.on_click(cx.listener(move |this, _, _, cx| connect(this, cx)))
            })
            .into_any_element(),
        ]
    } else {
        vec![
            button("text-generator-done", t("Done"), true, false, theme)
                .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
                .into_any_element(),
        ]
    };
    let footer = div()
        .flex()
        .items_center()
        .justify_between()
        .px_6()
        .py_4()
        .child(leading)
        .child(div().flex().gap_2().children(buttons))
        .into_any_element();
    wizard::card(
        "text-generator-dialog",
        576.,
        vec![header, wizard::panel("text-generator", body, theme), footer],
        theme,
        cx,
    )
}

/// `TextGenerationTaskPicker`: the task, its model picker, and Test for a generator's model.
fn task_picker(
    view: &mut SettingsView,
    key: &'static str,
    label: &str,
    settings: &Value,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let own = &settings[key];
    let selection = if own.is_object() {
        own.clone()
    } else {
        settings["textGenerationModelSelection"].clone()
    };
    let instance = selection["instanceId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let model = selection["model"].as_str().unwrap_or_default().to_owned();
    let testable = settings["textGenerators"].get(&instance).is_some();
    let test_key = format!("dialog-test:{key}");
    let shown = view
        .scratch
        .get(&test_key)
        .filter(|result| result["key"] == format!("{instance}:{model}"))
        .cloned();
    let testing = view.scratch.contains_key(&format!("{test_key}-running"));
    let status: Option<AnyElement> = match &shown {
        Some(result) if result["error"].is_string() => Some(
            div()
                .text_xs()
                .text_color(theme.error_foreground)
                .child(result["error"].as_str().unwrap_or_default().to_owned())
                .into_any_element(),
        ),
        Some(_) => Some(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(tr!("{} answered. It works.", _ = model))
                .into_any_element(),
        ),
        None if !own.is_object() => Some(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(t("Follows the text generation model"))
                .into_any_element(),
        ),
        None => None,
    };
    let picker = view.model_picker(&format!("dialog-task-{key}"), key, false, theme, cx);
    let test = testable.then(|| {
        let instance = instance.clone();
        let model = model.clone();
        let test_key = test_key.clone();
        widgets::outline_button(
            SharedString::from(format!("dialog-task-{key}-test")),
            None,
            if testing {
                ""
            } else {
                crate::i18n::meaning(0xf7c3_ae7a_79ed_e728, "Test")
            },
            true,
            theme,
        )
        .min_w(dp(46.))
        .when(testing, |button| {
            button
                .opacity(0.64)
                .child(icon("loader-circle", dp(14.), theme.foreground))
        })
        .when(!testing, |button| {
            button.on_click(cx.listener(move |this, _, _, cx| {
                let running = format!("{test_key}-running");
                put(this, &running, true);
                let weak = cx.entity().downgrade();
                let (instance, model, test_key) =
                    (instance.clone(), model.clone(), test_key.clone());
                this.session.update(cx, |session, cx| {
                    session.rpc(
                        "server.listTextGeneratorModels",
                        json!({ "id": instance, "test": true, "model": model }),
                        cx,
                        move |_, result, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.scratch.remove(&running);
                                put(
                                    this,
                                    &test_key,
                                    json!({
                                        "key": format!("{instance}:{model}"),
                                        "error": result.err(),
                                    }),
                                );
                                cx.notify();
                            });
                        },
                    );
                });
                cx.notify();
            }))
        })
    });
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(dp(2.))
                .pr_2()
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.foreground)
                        .child(label.to_owned()),
                )
                .children(status),
        )
        .child(picker)
        .child(div().min_w(dp(46.)).children(test))
        .into_any_element()
}

fn generator_models(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let (id, config) = editing(view, cx)?;
    let name = generator_name(&config);
    let data_key = format!("text-generator-models:{id}");
    view.load(
        &data_key,
        "server.listTextGeneratorModels",
        json!({ "id": id }),
        cx,
    );
    let (models, error) = match view.loaded(&data_key) {
        Some(crate::settings::Load::Ready(value)) => (value["models"].as_array().cloned(), None),
        Some(crate::settings::Load::Failed(error)) => (None, Some(error.clone())),
        _ => (None, None),
    };
    let description_text = match (&models, &error) {
        (Some(models), _) => tr!(
            "{count} models available. Pick one in a text generation model picker.",
            count = models.len()
        ),
        (None, Some(_)) => t("The model list couldn't load.").to_owned(),
        (None, None) => t("Loading the model list.").to_owned(),
    };
    let body: AnyElement = match (&models, &error) {
        (_, Some(error)) => div()
            .text_sm()
            .text_color(theme.error_foreground)
            .child(error.clone())
            .into_any_element(),
        (Some(models), _) => model_list(view, models, theme, window, cx),
        _ => icon("loader-circle", dp(16.), theme.muted_foreground).into_any_element(),
    };
    let refreshing = view.scratch.contains_key("dialog-refreshing");
    let refresh = {
        let id = id.clone();
        let name = name.clone();
        let data_key = data_key.clone();
        move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
            put(this, "dialog-refreshing", true);
            let weak = cx.entity().downgrade();
            let (id, name, data_key) = (id.clone(), name.clone(), data_key.clone());
            this.session.update(cx, |session, cx| {
                session.rpc(
                    "server.listTextGeneratorModels",
                    json!({ "id": id, "refresh": true }),
                    cx,
                    move |_, result, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.scratch.remove("dialog-refreshing");
                            if let Err(error) = result {
                                crate::toast::show(
                                    crate::toast::Toast::new(
                                        crate::toast::Kind::Error,
                                        tr!("Couldn't load {name} models", name),
                                    )
                                    .description(error),
                                    cx,
                                );
                            }
                            this.data.remove(&data_key);
                            cx.notify();
                        });
                    },
                );
            });
            cx.notify();
        }
    };
    let header = wizard::header(
        &tr!("{name} models", name),
        Some(description(description_text)),
        None,
        theme,
    );
    let footer = wizard::footer(vec![
        widgets::full_size(widgets::outline_button(
            "text-generator-models-refresh",
            Some("refresh-cw"),
            t("Refresh"),
            false,
            theme,
        ))
        .when(refreshing, |button| button.opacity(0.64))
        .when(!refreshing, |button| {
            button.on_click(cx.listener(move |this, _, _, cx| refresh(this, cx)))
        })
        .into_any_element(),
        button("text-generator-models-done", t("Done"), true, false, theme)
            .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
            .into_any_element(),
    ]);
    Some(wizard::card(
        "text-generator-models-dialog",
        448.,
        vec![header, dialog_panel(body), footer],
        theme,
        cx,
    ))
}

/// `TextGeneratorModelList` (read-only): a search over eight models, then the bordered list.
fn model_list(
    view: &mut SettingsView,
    models: &[Value],
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let mut column = div().flex().flex_col().gap_2();
    if models.len() > 8 {
        column = column.child(input(
            view,
            "dialog-model-search",
            t("Search models"),
            false,
            false,
            theme,
            window,
            cx,
        ));
    }
    let needle = text(view, "dialog-model-search").trim().to_lowercase();
    let shown: Vec<&Value> = models
        .iter()
        .filter(|model| {
            needle.is_empty()
                || model["id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&needle)
                || model["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&needle)
        })
        .collect();
    let divider = widgets::fade(theme.border, 0.6);
    let list = div()
        .id("dialog-model-list")
        .flex()
        .flex_col()
        .max_h(dp(320.))
        .overflow_y_scroll()
        .rounded(dp(8.))
        .border_1()
        .border_color(theme.border)
        .when(shown.is_empty(), |list| {
            list.child(
                div()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(t("No models match.")),
            )
        })
        .children(shown.into_iter().enumerate().map(|(index, model)| {
            let id = model["id"].as_str().unwrap_or_default().to_owned();
            let name = model["name"].as_str().unwrap_or(&id).to_owned();
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .text_sm()
                .when(index > 0, |row| row.border_t_1().border_color(divider))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_color(theme.foreground)
                                .child(name.clone()),
                        )
                        .when(name != id, |column| {
                            column.child(
                                div()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .font_family(crate::prefs::mono_font())
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(id),
                            )
                        }),
                )
        }));
    column.child(list).into_any_element()
}
