//! The speech models of the machine that transcribes, and what is done with them
//! (`useVoiceModels`).

use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::Duration;

use gpui_kit::{Context, Task, WeakEntity};
use serde_json::{Value, json};
use t3_client::voice::{Body, Endpoint, LONG, SHORT, VoiceError};

use crate::i18n::t;
use crate::settings::SettingsView;
use crate::toast::{Kind, Toast};
use crate::voice;

const SECOND: Duration = Duration::from_secs(1);

/// What a machine says of the model it holds in memory.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Memory {
    #[default]
    Unasked,
    Unknown,
    Said(String),
}

#[derive(Default)]
pub struct Catalog {
    endpoint: Option<Endpoint>,
    /// Lives as long as `endpoint` is shown: an answer that finds it gone is dropped.
    shown: Rc<()>,
    manages: bool,
    pub models: Vec<Value>,
    pub status: Option<Value>,
    failed: bool,
    busy: bool,
    /// The model whose download was asked for here.
    pub requested: Option<String>,
    load: Option<Task<()>>,
    progress: Option<Task<()>>,
    pub memory: Memory,
    watch: Option<Task<()>>,
}

pub enum Job {
    Download(String),
    /// Downloads a model and uses it.
    Install(String),
    Select(String),
    Cancel(String),
    Remove(String),
    Link(String),
    Unload,
    Hardware(String),
    Timeout(String),
}

impl Job {
    /// The title of the toast when it fails.
    fn failure(&self) -> &'static str {
        match self {
            Self::Download(_) | Self::Install(_) => t("Could not download the model"),
            Self::Select(_) => t("Could not select the model"),
            Self::Cancel(_) => t("Could not cancel the download"),
            Self::Remove(_) => t("Could not delete the model"),
            Self::Link(_) => t("Could not use a model from that path"),
            Self::Unload => t("Could not unload the model"),
            Self::Hardware(_) => t("Could not change transcription hardware"),
            Self::Timeout(_) => t("Could not change when the model unloads"),
        }
    }

    async fn run(&self, endpoint: Endpoint) -> Result<(), String> {
        let (path, body) = match self {
            Self::Install(id) => {
                let done = voice::install(&endpoint, id).await;
                return done.map(drop).map_err(str::to_owned);
            }
            Self::Download(id) => ("models/download", json!({"modelId": id})),
            Self::Select(id) => ("models/select", json!({"modelId": id})),
            Self::Cancel(id) => ("models/cancel", json!({"modelId": id})),
            Self::Remove(id) => ("models/remove", json!({"modelId": id})),
            Self::Link(path) => ("models/link", json!({"path": path})),
            Self::Unload => ("models/unload", json!({})),
            Self::Hardware(to) => ("acceleration", json!({"acceleration": to})),
            Self::Timeout(to) => ("model-unload-timeout", json!({"timeout": to})),
        };
        let limit = if matches!(self, Self::Download(_)) {
            LONG
        } else {
            SHORT
        };
        let done = voice::call(endpoint, format!("/api/voice/{path}"), Some(body), limit).await;
        done.map(drop).map_err(|error| error.to_string())
    }
}

async fn read(endpoint: Endpoint, benchmarks: bool) -> Result<(Value, Vec<Value>), VoiceError> {
    let (status, mut models) = voice::fetch(async move {
        let query: &[(&str, &str)] = if benchmarks {
            &[("benchmarks", "1")]
        } else {
            &[]
        };
        let get = reqwest::Method::GET;
        let path = "/api/voice/models";
        tokio::try_join!(
            t3_client::voice::get(&endpoint, "/api/voice/status"),
            t3_client::voice::request(&endpoint, get, path, query, Body::None, SHORT)
        )
    })
    .await??;
    let models = match models["models"].take() {
        Value::Array(models) => models,
        _ => Vec::new(),
    };
    Ok((status, models))
}

fn is_downloading(model: &Value) -> bool {
    model["state"] == "downloading" || model["state"] == "verifying"
}

impl Catalog {
    pub fn is_shown(&self) -> bool {
        self.endpoint.is_some()
    }

    pub fn is_loading(&self) -> bool {
        self.is_shown() && self.status.is_none() && !self.failed
    }

    /// The status of a machine that can transcribe.
    pub fn supported(&self) -> Option<&Value> {
        self.status
            .as_ref()
            .filter(|status| status["supported"] == true)
    }

    fn is_downloading(&self) -> bool {
        self.requested.is_some() || self.models.iter().any(is_downloading)
    }

    pub fn is_locked(&self) -> bool {
        self.busy || self.is_downloading() || !self.manages
    }

    pub fn can_cancel(&self) -> bool {
        self.manages && !self.busy
    }

    /// `model` as its card shows it: a download asked for here has begun.
    pub fn state<'a>(&self, model: &'a Value) -> &'a str {
        match model["state"].as_str().unwrap_or_default() {
            "downloadable" if model["id"].as_str() == self.requested.as_deref() => "downloading",
            state => state,
        }
    }
}

/// Runs `change` unless another machine is shown by now.
fn if_shown(
    view: &WeakEntity<SettingsView>,
    shown: &Weak<()>,
    cx: &mut gpui_kit::AsyncApp,
    change: impl FnOnce(&mut SettingsView, &mut Context<SettingsView>),
) -> bool {
    let changed = view.update(cx, |view, cx| {
        let live = shown.upgrade().is_some();
        if live {
            change(view, cx);
        }
        live
    });
    changed.unwrap_or(false)
}

/// Shows the models of the machine that transcribes, and keeps their progress current.
/// `is_open`: the rows under Advanced are on screen.
pub fn follow(view: &mut SettingsView, is_open: bool, cx: &mut Context<SettingsView>) {
    let Some(voice) = voice::handle(cx) else {
        return;
    };
    let place = voice.read(cx).place().clone();
    let id = match place.cloud {
        Some(_) => None,
        None => place.environment.or(place.here),
    };
    let host = view.host.read(cx);
    let machine = id.and_then(|id| host.machine_by_id(&id));
    let endpoint = machine.and_then(voice::endpoint);
    let manages = machine.is_some_and(|machine| machine.may("settings:write"));
    let catalog = &mut view.voice.catalog;
    if endpoint != catalog.endpoint {
        *catalog = Catalog {
            endpoint,
            ..Catalog::default()
        };
        refresh(view, cx);
    }
    let catalog = &mut view.voice.catalog;
    catalog.manages = manages;
    if catalog.is_downloading() && catalog.progress.is_none() {
        poll_progress(view, cx);
    }
    let catalog = &view.voice.catalog;
    let says = (catalog.status.as_ref()).is_some_and(|status| status["modelLoadState"].is_string());
    if says && is_open && !catalog.is_locked() && catalog.watch.is_none() {
        watch_memory(view, cx);
    } else if !is_open || catalog.is_locked() {
        view.voice.catalog.watch = None;
    }
}

fn refresh(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let catalog = &view.voice.catalog;
    let Some(endpoint) = catalog.endpoint.clone() else {
        return;
    };
    let shown = Rc::downgrade(&catalog.shown);
    view.voice.catalog.load = Some(cx.spawn(async move |this, cx| {
        let answer = read(endpoint, true).await;
        if_shown(&this, &shown, cx, |this, cx| {
            let catalog = &mut this.voice.catalog;
            catalog.load = None;
            match answer {
                Ok((status, models)) => {
                    (catalog.status, catalog.models) = (Some(status), models);
                }
                Err(error) => {
                    catalog.failed = true;
                    let title = t("Could not load transcription models");
                    let toast = Toast::new(Kind::Error, title).description(error.to_string());
                    crate::toast::show(toast, cx);
                }
            }
            cx.notify();
        });
    }));
}

fn poll_progress(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let catalog = &view.voice.catalog;
    let Some(endpoint) = catalog.endpoint.clone() else {
        return;
    };
    let shown = Rc::downgrade(&catalog.shown);
    view.voice.catalog.progress = Some(cx.spawn(async move |this, cx| {
        loop {
            let answer = read(endpoint.clone(), false).await;
            let mut goes_on = true;
            let live = if_shown(&this, &shown, cx, |this, cx| {
                let catalog = &mut this.voice.catalog;
                // What a full answer on its way says is newer.
                if let (Ok((status, models)), None) = (answer, &catalog.load) {
                    let models = keep_benchmarks(models, &catalog.models);
                    if catalog.status.as_ref() != Some(&status) || catalog.models != models {
                        (catalog.status, catalog.models) = (Some(status), models);
                        cx.notify();
                    }
                }
                goes_on = catalog.is_downloading();
                if !goes_on {
                    catalog.progress = None;
                }
            });
            if !live || !goes_on {
                return;
            }
            cx.background_executor().timer(SECOND).await;
        }
    }));
}

fn keep_benchmarks(mut models: Vec<Value>, before: &[Value]) -> Vec<Value> {
    let held: HashMap<&str, &Value> = before
        .iter()
        .filter(|model| !model["benchmark"].is_null())
        .filter_map(|model| Some((model["id"].as_str()?, &model["benchmark"])))
        .collect();
    for model in &mut models {
        let benchmark = model["id"].as_str().and_then(|id| held.get(id));
        if let Some(benchmark) = benchmark {
            model["benchmark"] = (*benchmark).clone();
        }
    }
    models
}

fn watch_memory(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let Some(endpoint) = view.voice.catalog.endpoint.clone() else {
        return;
    };
    view.voice.catalog.watch = Some(cx.spawn(async move |this, cx| {
        loop {
            let path = "/api/voice/status".to_owned();
            let status = voice::call(endpoint.clone(), path, None, SHORT).await;
            let said = status.ok().filter(|status| status["supported"] == true);
            let said = said.and_then(|status| status["modelLoadState"].as_str().map(str::to_owned));
            let memory = said.map_or(Memory::Unknown, Memory::Said);
            let kept = this.update(cx, |this, cx| {
                if this.voice.catalog.memory != memory {
                    this.voice.catalog.memory = memory;
                    cx.notify();
                }
            });
            if kept.is_err() {
                return;
            }
            cx.background_executor().timer(SECOND).await;
        }
    }));
}

pub fn run(view: &mut SettingsView, job: Job, cx: &mut Context<SettingsView>) {
    let catalog = &mut view.voice.catalog;
    let Some(endpoint) = catalog.endpoint.clone().filter(|_| catalog.manages) else {
        return;
    };
    let downloads = match &job {
        Job::Download(id) | Job::Install(id) => {
            catalog.requested = Some(id.clone());
            true
        }
        _ => {
            catalog.busy = true;
            false
        }
    };
    if matches!(job, Job::Unload) {
        catalog.memory = Memory::Unasked;
    }
    let shown = Rc::downgrade(&catalog.shown);
    cx.notify();
    cx.spawn(async move |this, cx| {
        let done = job.run(endpoint).await;
        if_shown(&this, &shown, cx, |this, cx| {
            let catalog = &mut this.voice.catalog;
            if downloads {
                catalog.requested = None;
            } else {
                catalog.busy = false;
            }
            match done {
                Ok(()) if matches!(job, Job::Link(_)) => {
                    this.inputs.remove(super::models::PATH);
                }
                Ok(()) => {}
                Err(message) => {
                    let toast = Toast::new(Kind::Error, job.failure()).description(message);
                    crate::toast::show(toast, cx);
                }
            }
            refresh(this, cx);
            cx.notify();
        });
        // The microphone button asks the machine again which model it has.
        cx.update(|cx| {
            if let Some(voice) = voice::handle(cx) {
                voice.update(cx, |voice, cx| voice.models_changed(cx));
            }
        });
    })
    .detach();
}
