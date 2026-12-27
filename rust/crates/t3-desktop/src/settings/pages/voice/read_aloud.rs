//! `ReadAloudSettingsSection`: who reads replies aloud, with which model, voice and speed.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement as _, KeyDownEvent, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, Window, div,
};
use serde_json::{Value, json};
use t3_client::voice::{Endpoint, LONG, SHORT};

use super::super::combobox::{Combobox, field_width};
use super::super::{Choice, FIT};
use super::models::{self, READING, Sort, Toolbar};
use super::{cloud, glyph, provider, size_label};
use crate::i18n::{language_name, meaning, t};
use crate::prefs::dp;
use crate::read_aloud::{self, PREVIEW, SPEEDS, Settings, Start, Status, company, provider_label};
use crate::settings::SettingsView;
use crate::settings::widgets::{self, Row};
use crate::theme::Theme;
use crate::ui::{Tipped as _, icon};
use crate::voice;

/// `CloudSpeechSynthesisProvider`.
const PROVIDERS: [&str; 3] = ["xai", "openrouter", "elevenlabs"];
/// `WORD_TIMING_MODEL_ID`.
const WORD_TIMING: &str = "word-timing";
const PATH: &str = "reading-model-path-search";
const VOICE: &str = "read-aloud-voice";
const SECOND: Duration = Duration::from_secs(1);

#[derive(Default)]
pub struct State {
    /// The environment and the provider the catalog is of.
    of: Option<(Endpoint, String)>,
    /// What was asked for them is dropped with this.
    asked: Asked,
    /// Something that changes the catalog happened outside this section.
    pub outdated: bool,
}

#[derive(Default)]
struct Asked {
    catalog: Value,
    failed: bool,
    keys: Value,
    load: Option<Task<()>>,
    poll: Option<Task<()>>,
    /// What runs on a model now, by its id.
    jobs: HashMap<String, Task<()>>,
    errors: HashMap<String, &'static str>,
    linking: Option<Task<()>>,
    link_failed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    Download,
    Cancel,
    Remove,
}

pub fn stop_preview(cx: &mut App) {
    if let Some(reader) = read_aloud::handle(cx) {
        reader.update(cx, |reader, cx| {
            if reader.id().is_some_and(|id| *id == PREVIEW) {
                reader.stop(cx);
            }
        });
    }
}

/// Changes the settings, which ends what is read with the old ones.
fn change(patch: &Value, cx: &mut App) {
    if let Some(reader) = read_aloud::handle(cx) {
        reader.update(cx, read_aloud::ReadAloud::stop);
    }
    read_aloud::save(patch, cx);
}

pub fn choose(provider: &str, environment: Option<&str>, cx: &mut App) {
    let patch = json!({
        "provider": provider,
        "environmentId": environment,
        "model": "",
        "voice": "",
    });
    change(&patch, cx);
}

fn is_remote(settings: &Settings) -> bool {
    !matches!(settings.provider.as_str(), "off" | "system")
}

fn is_downloading(install: &Value) -> bool {
    install["state"] == "downloading" || install["state"] == "verifying"
}

fn list<'a>(catalog: &'a Value, key: &str) -> &'a [Value] {
    catalog[key].as_array().map_or(&[], Vec::as_slice)
}

/// Asks the chosen environment for what the provider offers, once and after every change.
fn follow(view: &mut SettingsView, settings: &Settings, cx: &mut Context<SettingsView>) {
    let environment = settings.environment.as_deref();
    let machine = environment.and_then(|id| view.host.read(cx).machine_by_id(id));
    let endpoint = machine.and_then(voice::endpoint);
    let of = endpoint
        .filter(|_| is_remote(settings))
        .map(|endpoint| (endpoint, settings.provider.clone()));
    let state = &mut view.voice.reading;
    if of != state.of {
        *state = State {
            of,
            ..State::default()
        };
        load(view, cx);
    } else if std::mem::take(&mut state.outdated) {
        load(view, cx);
    }
}

fn load(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let state = &mut view.voice.reading;
    let Some((endpoint, provider)) = state.of.clone() else {
        return;
    };
    state.asked.poll = None;
    state.asked.load = Some(cx.spawn(async move |this, cx| {
        let path = format!("/api/voice/synthesis/{provider}/models");
        let catalog = voice::call(endpoint.clone(), path, None, SHORT).await;
        let keys = if provider == "local" {
            Value::Null
        } else {
            let path = "/api/voice/cloud/keys".to_owned();
            let keys = voice::call(endpoint, path, None, SHORT).await;
            keys.unwrap_or_default()
        };
        let _ = this.update(cx, |this, cx| {
            let asked = &mut this.voice.reading.asked;
            asked.load = None;
            asked.failed = catalog.is_err();
            asked.catalog = catalog.unwrap_or_default();
            asked.keys = keys;
            poll(this, cx);
            cx.notify();
        });
    }));
}

/// Looks again every second while something downloads.
fn poll(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let asked = &mut view.voice.reading.asked;
    let timing = &asked.catalog["wordTimingModel"];
    let models = list(&asked.catalog, "models").iter();
    let runs = !asked.jobs.is_empty()
        || is_downloading(timing)
        || models.map(|model| &model["install"]).any(is_downloading);
    if !runs || asked.load.is_some() || asked.poll.is_some() {
        return;
    }
    asked.poll = Some(cx.spawn(async move |this, cx| {
        cx.background_executor().timer(SECOND).await;
        let _ = this.update(cx, |this, cx| {
            // `load` drops this task, which has nothing left to do.
            if let Some(running) = this.voice.reading.asked.poll.take() {
                running.detach();
            }
            load(this, cx);
        });
    }));
}

fn run(view: &mut SettingsView, job: Job, id: &str, cx: &mut Context<SettingsView>) {
    let state = &mut view.voice.reading;
    let Some((endpoint, _)) = state.of.clone() else {
        return;
    };
    let action = match job {
        Job::Download => "download",
        Job::Cancel => "cancel",
        Job::Remove => "remove",
    };
    let model = id.to_owned();
    let place = endpoint.clone();
    let task = cx.spawn(async move |this, cx| {
        let path = format!("/api/voice/synthesis/local/models/{action}");
        let limit = if job == Job::Download { LONG } else { SHORT };
        let body = json!({ "modelId": model });
        let answer = voice::call(endpoint, path, Some(body), limit).await;
        let _ = this.update(cx, |this, cx| {
            let asked = &mut this.voice.reading.asked;
            // A download that is cancelled still answers, after what cancelled it.
            if let Some(done) = asked.jobs.remove(&job_key(job, &model)) {
                done.detach();
            }
            match answer {
                Ok(catalog) => {
                    // A cancelled download also succeeds, with the model still to be had.
                    let entry = list(&catalog, "models").iter();
                    let entry = entry.into_iter().find(|entry| entry["id"] == *model);
                    let installed =
                        entry.is_some_and(|entry| entry["install"]["state"] == "installed");
                    if job == Job::Download && installed {
                        use_downloaded(this, &place, &model, cx);
                    }
                }
                Err(_) => {
                    let error = if job == Job::Download {
                        t(
                            "Could not download the model. Check the environment’s connection and disk space.",
                        )
                    } else {
                        t("Could not change the model. Try again.")
                    };
                    asked.errors.insert(model, error);
                }
            }
            load(this, cx);
            cx.notify();
        });
    });
    let asked = &mut state.asked;
    asked.errors.remove(id);
    asked.jobs.insert(job_key(job, id), task);
    poll(view, cx);
    cx.notify();
}

/// A cancel runs beside the download it ends.
fn job_key(job: Job, id: &str) -> String {
    if job == Job::Cancel {
        format!("{id}/cancel")
    } else {
        id.to_owned()
    }
}

/// Reads with the model that was downloaded, unless the settings have moved on.
fn use_downloaded(
    view: &SettingsView,
    place: &Endpoint,
    model: &str,
    cx: &mut Context<SettingsView>,
) {
    let settings = Settings::read(cx);
    let of = view.voice.reading.of.as_ref();
    let is_shown = of.is_some_and(|(endpoint, provider)| endpoint == place && provider == "local");
    if settings.provider == "local" && is_shown {
        read_aloud::save(&json!({ "model": model, "voice": "" }), cx);
    }
}

fn link(view: &mut SettingsView, path: String, cx: &mut Context<SettingsView>) {
    let state = &mut view.voice.reading;
    let Some((endpoint, _)) = state.of.clone() else {
        return;
    };
    state.asked.link_failed = false;
    state.asked.linking = Some(cx.spawn(async move |this, cx| {
        let route = "/api/voice/synthesis/local/models/link".to_owned();
        let body = json!({ "path": path });
        let answer = voice::call(endpoint, route, Some(body), SHORT).await;
        let _ = this.update(cx, |this, cx| {
            let asked = &mut this.voice.reading.asked;
            asked.linking = None;
            asked.link_failed = answer.is_err();
            if answer.is_ok() {
                this.inputs.remove(PATH);
            }
            load(this, cx);
            cx.notify();
        });
    }));
    cx.notify();
}

fn red(text: impl Into<SharedString>, theme: &Theme) -> gpui_kit::Div {
    div().text_color(theme.destructive).child(text.into())
}

fn provider_row(
    view: &SettingsView,
    settings: &Settings,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let off = || meaning(0xdae7_32e3_0148_d98c, "Off");
    let unavailable = || t("Chosen environment (unavailable)");
    let on = |id: &str, provider: &str| json!([provider, id]);
    let chosen = settings.environment.as_deref().unwrap_or_default();
    let host = view.host.read(cx);
    let machines = host.listed_machines();
    let machine = host.machine_by_id(chosen);
    let label = machine.map(|machine| machine.environment_label().to_owned());
    let is_cloud = is_remote(settings) && settings.provider != "local";
    let mut choices = vec![
        Choice {
            mark: Some(glyph("volume-x")),
            ..Choice::new(on("", "off"), off())
        },
        Choice {
            heading: Some(t("On this device").into()),
            mark: Some(glyph("volume-2")),
            ..Choice::new(on("", "system"), t("System voices"))
        },
    ];
    let mut heading = Some(SharedString::from(t("On an environment")));
    for machine in &machines {
        if let Some(id) = machine.environment_id() {
            choices.push(Choice {
                heading: heading.take(),
                mark: Some(glyph("monitor")),
                ..Choice::new(on(id, "local"), machine.environment_label().to_owned())
            });
        }
    }
    for machine in &machines {
        let Some(id) = machine.environment_id() else {
            continue;
        };
        let label = machine.environment_label();
        let mut heading = Some(tr!("Cloud via {}", _ = label).into());
        for name in PROVIDERS {
            choices.push(Choice {
                heading: heading.take(),
                mark: Some(provider(name)),
                suffix: Some(format!("via {label}").into()),
                ..Choice::new(on(id, name), provider_label(name))
            });
        }
    }
    let current = on(chosen, &settings.provider);
    if !choices.iter().any(|choice| choice.value == current) {
        let name = PROVIDERS
            .into_iter()
            .find(|name| *name == settings.provider);
        choices.push(Choice {
            selected_label: name.map(|name| provider_label(name).into()),
            mark: Some(name.map_or_else(|| glyph("monitor"), provider)),
            suffix: name.map(|_| format!("via {}", t("unavailable environment")).into()),
            ..Choice::new(current.clone(), unavailable())
        });
    }
    let asked = &view.voice.reading.asked;
    let company = company(&settings.provider);
    let description = if is_cloud && asked.keys[&settings.provider] == false {
        red(
            match &label {
                Some(environment) => tr!(
                    "{environment} has no {company} API key. Add one with the key button.",
                    environment,
                    company
                ),
                None => tr!(
                    "This environment has no {company} API key. Add one with the key button.",
                    company
                ),
            },
            theme,
        )
    } else if is_remote(settings) && asked.failed {
        red(
            t(
                "Could not load speech models. Check the selected environment and provider configuration.",
            ),
            theme,
        )
    } else if let Some(error) = asked.catalog["error"]
        .as_str()
        .filter(|text| !text.is_empty())
    {
        red(error.to_owned(), theme)
    } else {
        div().child(t(
            "Read completed replies with the play button beside Copy. Hosted providers receive the response text through the selected environment; a local model runs on it.",
        ))
    };
    let select = view.select(
        "read-aloud-provider",
        &current,
        choices,
        FIT,
        theme,
        cx,
        |this, value, cx| {
            let part = |at: usize| value[at].as_str().unwrap_or_default().to_owned();
            let (provider, environment) = (part(0), part(1));
            match provider.as_str() {
                "off" | "system" => choose(&provider, None, cx),
                "local" => choose(&provider, Some(&environment), cx),
                // A hosted provider is confirmed in its key dialog first.
                _ => cloud::open(this, provider, environment, true, cx),
            }
        },
    );
    let key = (is_cloud && label.is_some()).then(|| {
        let (provider, environment) = (settings.provider.clone(), chosen.to_owned());
        widgets::ghost_button("read-aloud-manage-key", None, None, 28., theme)
            .child(icon("key-round", dp(16.), theme.muted_foreground))
            .tip(t("Manage key"))
            .on_click(cx.listener(move |this, _, _, cx| {
                cloud::open(this, provider.clone(), environment.clone(), true, cx);
            }))
    });
    Row::new(t("Speech provider"))
        .description_element(description)
        .control(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(dp(6.))
                .child(select)
                .children(key),
        )
        .render(theme)
}

fn job_button(
    id: impl Into<SharedString>,
    mark: Option<&'static str>,
    label: impl Into<SharedString>,
    enabled: bool,
    on_click: impl Fn(&mut SettingsView, &mut Context<SettingsView>) + 'static,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let mark = mark.map(|name| icon(name, dp(16.), theme.muted_foreground));
    let mark = mark.map(gpui_kit::IntoElement::into_any_element);
    let button = widgets::outline_button_with(id.into(), mark, label, false, theme);
    if enabled {
        button.on_click(cx.listener(move |this, _, _, cx| on_click(this, cx)))
    } else {
        button.opacity(0.64).cursor_default()
    }
}

/// An `icon-sm` button with a tooltip.
#[allow(clippy::too_many_arguments)]
fn glyph_button(
    id: String,
    (name, size): (&'static str, f32),
    tip: impl Into<SharedString>,
    enabled: bool,
    job: Job,
    model: &str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let model = model.to_owned();
    let click = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
        run(this, job, &model, cx);
    };
    job_button(id, None, "", enabled, click, theme, cx)
        .w(dp(28.))
        .px_0()
        .child(icon(name, dp(size), theme.muted_foreground))
        .tip(tip.into())
        .into_any_element()
}

/// Whether this app may change what the environment has.
fn manages(view: &SettingsView, settings: &Settings, scope: &str, cx: &App) -> bool {
    let id = settings.environment.as_deref().unwrap_or_default();
    let machine = view.host.read(cx).machine_by_id(id);
    machine.is_some_and(|machine| machine.may(scope))
}

/// `LocalSpeechModel`.
fn card(
    view: &SettingsView,
    model: &Value,
    selected: bool,
    manages: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let text = |key: &str| model[key].as_str().unwrap_or_default();
    let (id, name, install) = (text("id"), text("name"), &model["install"]);
    let asked = &view.voice.reading.asked;
    let state = install["state"].as_str().unwrap_or_default();
    let free = manages && !asked.jobs.contains_key(id);
    let small = |line: String| {
        div()
            .mt(dp(2.))
            .text_size(dp(11.))
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(line)
    };
    let badge = (model["recommended"] == true).then(|| {
        let id = SharedString::from(format!("reading-model-star-{id}"));
        models::badge(id, "star", t("Recommended"), None, theme)
    });
    let languages: Vec<&str> = list(model, "languages")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let languages = match languages.as_slice() {
        [] => None,
        [only] => Some(language_name(only).to_owned()),
        all => Some(tr!("{count} languages", count = all.len())),
    };
    let description = Some(text("description")).filter(|text| !text.is_empty());
    let details = div()
        .min_w_0()
        .flex_1()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(dp(6.))
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(name.to_owned()),
                )
                .children(badge),
        )
        .children(description.map(|text| {
            div()
                .mt(dp(2.))
                .text_xs()
                .line_height(dp(18.))
                .text_color(theme.muted_foreground)
                .child(text.to_owned())
        }))
        .child(
            crate::prefs::tabular(div())
                .mt_1()
                .flex()
                .flex_wrap()
                .gap_x_3()
                .gap_y_1()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .children(languages)
                .child(size_label(install, "size")),
        )
        .children(
            install["linkedFrom"]
                .as_str()
                .map(|path| small(tr!("Using your file at {}", _ = path))),
        )
        .when(is_downloading(install), |details| {
            details.child(models::progress(state, super::percent(install), theme))
        })
        .children(
            asked
                .errors
                .get(id)
                .map(|error| red(*error, theme).mt_1().text_xs().line_height(dp(16.))),
        );
    let key = |kind: &str| format!("reading-model-{kind}-{id}");
    let owned = id.to_owned();
    let main = if is_downloading(install) {
        let tip = tr!("Cancel {name} download", name);
        let mark = ("x", 14.);
        glyph_button(
            key("cancel"),
            mark,
            tip,
            manages,
            Job::Cancel,
            id,
            theme,
            cx,
        )
    } else if state == "downloadable" {
        let click = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
            run(this, Job::Download, &owned, cx);
        };
        let label = t("Download");
        job_button(key("get"), Some("download"), label, free, click, theme, cx).into_any_element()
    } else if selected {
        models::selected_mark(theme)
    } else {
        let click = move |_: &mut SettingsView, cx: &mut Context<SettingsView>| {
            change(&json!({ "model": owned, "voice": "" }), cx);
        };
        job_button(key("use"), None, t("Use model"), true, click, theme, cx).into_any_element()
    };
    let remove = (state == "installed").then(|| {
        let (mark, tip) = if install["linkedFrom"].is_null() {
            ("trash-2", tr!("Delete {name}", name))
        } else {
            let tip = tr!("Stop using your {name} file; the file stays on disk", name);
            ("unplug", tip)
        };
        let mark = (mark, 16.);
        glyph_button(key("remove"), mark, tip, free, Job::Remove, id, theme, cx)
    });
    let beside = widgets::place() - 58. >= models::BESIDE;
    let buttons = div()
        .flex()
        .flex_none()
        .flex_wrap()
        .items_center()
        .gap(dp(6.))
        .child(main)
        .children(remove);
    div()
        .px_3()
        .py_3()
        .flex()
        .when(beside, |row| row.items_start().gap_4())
        .when(!beside, |row| row.flex_col().gap(dp(10.)))
        .child(details)
        .child(buttons)
        .into_any_element()
}

fn standing(model: &Value, selected: &str) -> u8 {
    match model["install"]["state"].as_str() {
        _ if model["id"] == selected => 0,
        Some("installed") => 1,
        Some("downloading" | "verifying") => 2,
        _ => 3,
    }
}

/// The models the toolbar leaves, in its order.
fn filtered<'a>(models: &'a [Value], selected: &str, toolbar: &Toolbar) -> Vec<&'a Value> {
    let query = toolbar.query.trim().to_lowercase();
    let mut kept: Vec<&Value> = models
        .iter()
        .filter(|model| {
            let text = |key: &str| model[key].as_str().unwrap_or_default();
            let speaks = |code: &String| {
                let languages = model["languages"].as_array();
                languages.is_none_or(|known| known.iter().any(|known| known == code.as_str()))
            };
            let named = format!("{} {}", text("name"), text("description"));
            toolbar.picked.iter().all(speaks)
                && (!toolbar.downloaded_only || model["install"]["state"] == "installed")
                && named.to_lowercase().contains(&query)
        })
        .collect();
    if toolbar.sort == Sort::Size {
        kept.sort_by_key(|model| model["install"]["size"].as_u64().unwrap_or(0));
    } else {
        kept.sort_by_key(|model| (standing(model, selected), model["recommended"] != true));
    }
    kept
}

/// `LocalSpeechModelLink`.
fn link_form(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let hint = t("Already downloaded elsewhere? Paste the model file or folder path");
    let field = view
        .unframed_field(PATH, "", hint, window, cx, |_, _, _| {})
        .text_xs();
    let input = view.inputs[PATH].clone();
    let focused = input.read(cx).focus_handle(cx).is_focused(window);
    let path = input.read(cx).value().to_string();
    let asked = &view.voice.reading.asked;
    let ready = asked.linking.is_none() && !path.trim().is_empty();
    let error = asked.link_failed.then(|| {
        red(t("No speech model file was found at that path."), theme)
            .mt_1()
            .text_xs()
            .line_height(dp(16.))
    });
    let submitted = path.clone();
    let field = widgets::field(theme, None)
        .w_full()
        // `Input size="compact"`.
        .h(dp(30.))
        .rounded(dp(6.))
        .when(focused, |field| widgets::focus_ring(field, theme))
        .capture_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
            if event.keystroke.key == "enter" {
                cx.stop_propagation();
                if ready {
                    link(this, submitted.clone(), cx);
                }
            }
        }))
        .child(div().flex_1().min_w_0().child(field));
    let click = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
        link(this, path.clone(), cx);
    };
    let label = t("Use existing");
    let button = job_button("reading-model-link", None, label, ready, click, theme, cx);
    div()
        .mb_2()
        .flex()
        .gap_2()
        .map(|form| {
            if widgets::place() - 32. >= models::BESIDE {
                form.items_center()
            } else {
                form.flex_col().items_start()
            }
        })
        .child(
            div()
                .flex_1()
                .w_full()
                .min_w_0()
                .child(field)
                .children(error),
        )
        .child(button)
        .into_any_element()
}

/// `LocalSpeechModelBrowser`.
fn browser(
    view: &mut SettingsView,
    settings: &Settings,
    models: &[Value],
    selected: &str,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let toolbar = models::toolbar(view, &READING, models, theme, window, cx);
    let mut kept = filtered(models, selected, &toolbar);
    let none = kept.is_empty();
    // The model that is used stays in the list.
    if !kept.iter().any(|model| model["id"] == selected) {
        let own = models.iter().find(|model| model["id"] == selected);
        kept.splice(0..0, own);
    }
    let writes = manages(view, settings, "settings:write", cx);
    let cards = kept
        .into_iter()
        .map(|model| card(view, model, model["id"] == selected, writes, theme, cx))
        .collect();
    let list = models::shelf_list(view, "reading-models", cards, none, theme);
    let links = writes && manages(view, settings, "filesystem:read", cx);
    let form = links.then(|| link_form(view, theme, window, cx));
    Row::new(t("Models"))
        .description(t(
            "Downloaded once to the selected environment, which reads replies without the text leaving it.",
        ))
        .children(div().child(toolbar.row).child(list).children(form))
        .render(theme)
}

/// `WordTimingRow`.
fn timing_row(
    view: &SettingsView,
    settings: &Settings,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let asked = &view.voice.reading.asked;
    let install = asked
        .catalog
        .get("wordTimingModel")
        .filter(|m| m.is_object())?;
    let writes = manages(view, settings, "settings:write", cx);
    let free = writes && !asked.jobs.contains_key(WORD_TIMING);
    let row = Row::new(t("Word timing"));
    let row = if let Some(error) = asked.errors.get(WORD_TIMING) {
        row.description_element(red(*error, theme))
    } else if install["state"] == "verifying" {
        row.description(t("Verifying download…"))
    } else if install["state"] == "downloading" {
        let percent = super::percent(install);
        row.description(tr!("{percent}% downloaded", percent))
    } else {
        row.description(t(
            "Follows each spoken word exactly and starts reading right at the word you pick. Without it, the highlight is estimated. The model is for non-commercial use only.",
        ))
    };
    let id = "word-timing-button";
    let control = if is_downloading(install) {
        let tip = t("Cancel word timing download");
        let mark = ("x", 14.);
        glyph_button(
            id.into(),
            mark,
            tip,
            writes,
            Job::Cancel,
            WORD_TIMING,
            theme,
            cx,
        )
    } else if install["state"] == "installed" {
        let tip = t("Delete the word timing model");
        let mark = ("trash-2", 16.);
        glyph_button(
            id.into(),
            mark,
            tip,
            free,
            Job::Remove,
            WORD_TIMING,
            theme,
            cx,
        )
    } else {
        let label = tr!("Download {size}", size = size_label(install, "size"));
        let click = |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
            run(this, Job::Download, WORD_TIMING, cx);
        };
        job_button(id, Some("download"), label, free, click, theme, cx).into_any_element()
    };
    Some(row.control(control).render(theme))
}

fn voice_row(
    view: &mut SettingsView,
    settings: &Settings,
    entry: Option<&Value>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let voices = entry.map_or(&[][..], |entry| list(entry, "voices"));
    let control = if voices.is_empty() {
        let width = Some(field_width());
        view.text_field(
            VOICE,
            &settings.voice,
            t("Default voice"),
            width,
            window,
            cx,
            |_, text, cx| change(&json!({ "voice": text }), cx),
        )
        .into_any_element()
    } else {
        let names = entry.map_or(&Value::Null, |entry| &entry["voiceNames"]);
        let default = meaning(0x3a00_471c_7a24_c9ca, "Default");
        let mut entries = vec![json!({ "id": "", "name": default })];
        entries.extend(voices.iter().filter_map(Value::as_str).map(|voice| {
            let name = names[voice].as_str().unwrap_or(voice);
            json!({ "id": voice, "name": name })
        }));
        let current = settings.voice.clone();
        let field = Combobox {
            id: VOICE,
            entries: &entries,
            value: &settings.voice,
            hint: t("Search voices"),
            empty: t("No voice matches."),
            shows_ids: false,
        };
        let field = field.render(view, theme, window, cx, move |_, voice, cx| {
            if voice != current {
                change(&json!({ "voice": voice }), cx);
            }
        });
        div().w(dp(field_width())).child(field).into_any_element()
    };
    Row::new(meaning(0x19e2_a9ff_13a4_9122, "Voice"))
        .description(t("An empty value uses the provider’s default voice."))
        .control(control)
        .render(theme)
}

fn preview_row(
    settings: &Settings,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let reader = read_aloud::handle(cx)?;
    let state = reader.read(cx);
    let runs = state.id().is_some_and(|id| *id == PREVIEW) && state.status() != Status::Failed;
    let row = Row::new(meaning(0xc4bc_1428_4dfb_850e, "Preview"));
    let row = match state.error_of(PREVIEW) {
        Some(error) => row.description(error.clone()),
        None => row.description(t("Play a short sample using the selected speech provider.")),
    };
    let label = if runs {
        t("Stop preview")
    } else {
        t("Play preview")
    };
    let settings = settings.clone();
    let button = widgets::outline_button("read-aloud-try", None, label, false, theme).on_click(
        move |_, _, cx| {
            reader.update(cx, |reader, cx| {
                if runs {
                    return reader.stop(cx);
                }
                let text = t("This is T3 Code. Your agent’s response is ready to read aloud.");
                let settings = settings.clone();
                reader.start(PREVIEW.into(), text.into(), settings, Start::Top, false, cx);
            });
        },
    );
    Some(row.control(button).render(theme))
}

pub fn rows(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let settings = Settings::read(cx);
    follow(view, &settings, cx);
    let mut rows = vec![provider_row(view, &settings, theme, cx)];
    if settings.is_off() {
        return rows;
    }
    let catalog = Rc::new(view.voice.reading.asked.catalog.clone());
    let models = list(&catalog, "models");
    let selected = if settings.model.is_empty() {
        catalog["defaultModel"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    } else {
        settings.model.clone()
    };
    let local: Vec<Value> = models
        .iter()
        .filter(|model| settings.provider == "local" && model["install"].is_object())
        .cloned()
        .collect();
    if !local.is_empty() {
        rows.push(browser(
            view, &settings, &local, &selected, theme, window, cx,
        ));
    }
    let is_cloud = is_remote(&settings) && settings.provider != "local";
    if is_cloud && catalog["supportsModelSelection"] == true && !models.is_empty() {
        let current = selected.clone();
        let field = Combobox {
            id: "read-aloud-model",
            entries: models,
            value: &selected,
            hint: t("Search speech models"),
            empty: t("No speech model matches."),
            shows_ids: true,
        };
        let field = field.render(view, theme, window, cx, move |_, next, cx| {
            if !next.is_empty() && next != current {
                change(&json!({ "model": next, "voice": "" }), cx);
            }
        });
        rows.push(
            Row::new(meaning(0xb4ce_3aed_bbaf_7da7, "Model"))
                .description(tr!(
                    "The {company} model that reads replies aloud.",
                    company = company(&settings.provider)
                ))
                .control(div().w(dp(field_width())).child(field))
                .render(theme),
        );
    }
    let has_voices = catalog["supportsVoiceSelection"] == true && !models.is_empty();
    if settings.provider == "system" || has_voices {
        let entry = models.iter().find(|entry| entry["id"] == *selected);
        rows.push(voice_row(view, &settings, entry, theme, window, cx));
    }
    let speeds = SPEEDS.map(|speed| Choice::new(speed, read_aloud::speed_label(speed)));
    let select = view.select(
        "read-aloud-speed",
        &json!(settings.speed),
        speeds.to_vec(),
        FIT,
        theme,
        cx,
        |_, speed, cx| change(&json!({ "speed": speed }), cx),
    );
    rows.push(
        Row::new(t("Speed"))
            .description(t("Playback speed."))
            .control(select)
            .render(theme),
    );
    rows.extend(timing_row(view, &settings, theme, cx));
    let skips = settings.skip_code;
    let skip = widgets::switch("read-aloud-skip-code", skips, false, theme).on_click(cx.listener(
        move |_, _, _, cx| {
            change(&json!({ "skipCodeBlocks": !skips }), cx);
            cx.notify();
        },
    ));
    rows.push(
        Row::new(t("Skip code blocks"))
            .description(t(
                "Read the prose and inline identifiers without narrating fenced code blocks.",
            ))
            .control(skip)
            .render(theme),
    );
    rows.extend(preview_row(&settings, theme, cx));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_models_are_narrowed_and_ordered_as_asked() {
        let model = |id: &str, size: u32, codes: Value, state: &str, recommended: bool| {
            json!({
                "id": id, "name": id, "languages": codes, "recommended": recommended,
                "install": {"state": state, "size": size},
            })
        };
        let models = [
            model("far", 3, json!(["en", "pl"]), "downloadable", false),
            model("best", 4, json!(["pl"]), "downloadable", true),
            model("any", 1, Value::Null, "installed", false),
            model("used", 9, json!(["en"]), "installed", false),
        ];
        let ids = |languages: &[&str], sort, downloaded_only| -> Vec<String> {
            let toolbar = Toolbar {
                row: div(),
                query: String::new(),
                picked: languages.iter().map(|code| (*code).to_owned()).collect(),
                sort,
                downloaded_only,
            };
            let kept = filtered(&models, "used", &toolbar);
            kept.iter()
                .map(|m| m["id"].as_str().unwrap().into())
                .collect()
        };
        assert_eq!(
            ids(&[], Sort::Recommended, false),
            ["used", "any", "best", "far"]
        );
        assert_eq!(ids(&["pl"], Sort::Size, false), ["any", "far", "best"]);
        assert_eq!(ids(&["en"], Sort::Size, true), ["any", "used"]);
    }
}
