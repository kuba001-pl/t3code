//! The first model: chosen and downloaded beside the mic on this computer, else in the "Set up
//! voice input" dialog (`loadSetupCatalog`, `downloadSetupModel`, `VoiceInputSetup.tsx`).

use std::time::Duration;

use gpui_kit::{Context, SharedString, Task};
use serde_json::{Value, json};
use t3_client::voice::{Endpoint, LONG, SHORT};

use super::{Editor, Voice, call, text};
use crate::i18n::t;
use crate::settings::store::client_read;
use crate::toast::{Kind, Toast};

pub struct Setup {
    pub editor: Editor,
    pub open: bool,
    /// Choosing the model, then the microphone.
    pub step: u8,
    pub model: Option<Value>,
    pub recommended: bool,
    /// The language the offered model was chosen for.
    pub language: Option<String>,
    pub downloading: bool,
    pub(super) inline: bool,
    pub catalog_failed: bool,
    pub error: Option<SharedString>,
    task: Option<Task<()>>,
    polling: Option<Task<()>>,
}

impl Setup {
    pub fn progress(&self) -> (f64, f64) {
        let number = |key: &str| self.model.as_ref().and_then(|model| model[key].as_f64());
        (
            number("downloaded").unwrap_or(0.),
            number("size").unwrap_or(0.),
        )
    }

    fn model_id(&self) -> Option<String> {
        Some(self.model.as_ref()?["id"].as_str()?.to_owned())
    }
}

async fn catalog(endpoint: Endpoint, benchmarks: bool) -> Option<Vec<Value>> {
    let answer = super::fetch(async move {
        let query: &[(&str, &str)] = if benchmarks {
            &[("benchmarks", "1")]
        } else {
            &[]
        };
        let (get, none) = (reqwest::Method::GET, t3_client::voice::Body::None);
        t3_client::voice::request(&endpoint, get, "/api/voice/models", query, none, SHORT).await
    });
    let mut answer = answer.await.ok()?.ok()?;
    match answer["models"].take() {
        Value::Array(models) => Some(models),
        _ => None,
    }
}

impl Voice {
    fn endpoint(&self) -> Option<Endpoint> {
        self.key.as_ref().map(|key| key.endpoint.clone())
    }

    /// The destination has no model yet.
    pub(super) fn offer_setup(&mut self, editor: Editor, cx: &mut Context<Self>) {
        let Some(endpoint) = self.endpoint() else {
            return;
        };
        // On this machine the recommended model downloads straight away, beside the mic.
        let inline = self.place.is_here && editor.inline_setup;
        let load = cx.spawn(async move |this, cx| {
            let models = catalog(endpoint, true).await;
            let _ = this.update(cx, |this, cx| this.offer(models, cx));
        });
        self.setup = Some(Setup {
            editor,
            open: !inline,
            step: 0,
            model: None,
            recommended: false,
            language: None,
            downloading: false,
            inline,
            catalog_failed: false,
            error: None,
            task: Some(load),
            polling: None,
        });
        cx.notify();
    }

    fn offer(&mut self, models: Option<Vec<Value>>, cx: &mut Context<Self>) {
        let status = self.status().cloned().unwrap_or_default();
        let intent = client_read("speechLanguage", cx);
        let offer = text::choose_setup_model(
            models.as_deref().unwrap_or_default(),
            status["modelId"].as_str().unwrap_or_default(),
            intent.as_str().unwrap_or("auto"),
            &crate::i18n::preferred_languages(),
            status["benchmarkTier"].as_str(),
        );
        let Some(setup) = &mut self.setup else {
            return;
        };
        setup.catalog_failed = models.is_none();
        cx.notify();
        let Some(offer) = offer else {
            // Without a model there is a choice to make, which needs the dialog.
            (setup.open, setup.inline, setup.model) = (true, false, None);
            setup.error = Some(if models.is_some() {
                t("No model matches your language. Choose a model or change the language in Voice settings.").into()
            } else {
                t("Could not load transcription models. Check the connection and try again.").into()
            });
            return;
        };
        setup.model = Some(offer.model);
        setup.recommended = offer.recommended;
        setup.language = offer.language;
        setup.error = None;
        if setup.inline {
            self.download_model(cx);
        }
    }

    pub fn retry_catalog(&mut self, cx: &mut Context<Self>) {
        if let Some(setup) = self.setup.take() {
            self.offer_setup(setup.editor, cx);
        }
    }

    pub fn download_model(&mut self, cx: &mut Context<Self>) {
        let Some(endpoint) = self.endpoint() else {
            return;
        };
        let Some(setup) = self.setup.as_mut().filter(|setup| !setup.downloading) else {
            return;
        };
        let Some(id) = setup.model_id() else {
            return;
        };
        (setup.downloading, setup.error) = (true, None);
        cx.notify();
        let (polled, asked) = (endpoint.clone(), id.clone());
        setup.polling = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let models = catalog(polled.clone(), false).await.unwrap_or_default();
                let model = models.into_iter().find(|model| model["id"] == *asked);
                let going = this.update(cx, |this, cx| {
                    let setup = this.setup.as_mut().filter(|setup| setup.downloading);
                    let Some(setup) = setup else {
                        return false;
                    };
                    if model.is_some() && setup.model != model {
                        setup.model = model;
                        cx.notify();
                    }
                    true
                });
                if !going.unwrap_or(false) {
                    return;
                }
            }
        }));
        setup.task = Some(cx.spawn(async move |this, cx| {
            let result = install(&endpoint, &id).await;
            let status = match &result {
                Ok(_) => {
                    let path = "/api/voice/status".into();
                    call(endpoint, path, None, SHORT).await.ok()
                }
                Err(_) => None,
            };
            let _ = this.update(cx, |this, cx| this.downloaded(&id, result, status, cx));
        }));
    }

    fn downloaded(
        &mut self,
        id: &str,
        result: Result<bool, &'static str>,
        status: Option<Value>,
        cx: &mut Context<Self>,
    ) {
        let unreachable =
            t("Could not download the model. Check this environment's connection and try again.");
        let failure = match (&result, &status) {
            (Err(message), _) => Some(*message),
            (Ok(_), None) => Some(unreachable),
            (Ok(complete), Some(status)) => {
                let ready = *complete
                    && status["supported"] == true
                    && status["modelId"] == id
                    && status["state"] != "missing-model";
                (!ready).then(|| t("The model is not ready. Try downloading it again."))
            }
        };
        if let Some(status) = status {
            self.status = Some(Some(status));
        }
        cx.notify();
        let Some(setup) = &mut self.setup else {
            return;
        };
        setup.polling = None;
        if failure.is_none() && setup.inline {
            self.setup = None;
            let toast = Toast::new(Kind::Success, t("Voice input is ready"));
            let toast = toast.description(t("Press the microphone to start dictating."));
            crate::toast::show(toast, cx);
            return;
        }
        // A failure beside the mic opens the dialog, which explains it and offers the retry.
        (setup.open, setup.inline, setup.downloading) = (true, false, false);
        setup.step = if failure.is_none() { 1 } else { setup.step };
        setup.error = failure.map(Into::into);
    }

    pub fn cancel_download(&mut self, cx: &mut Context<Self>) {
        let id = self.setup.take().and_then(|setup| setup.model_id());
        cx.notify();
        if let Some((endpoint, id)) = self.endpoint().zip(id) {
            cx.spawn(async move |_, _| {
                let body = json!({"modelId": id});
                let path = "/api/voice/models/cancel".into();
                if let Err(error) = call(endpoint, path, Some(body), SHORT).await {
                    eprintln!("voice: could not cancel the download: {error}");
                }
            })
            .detach();
        }
    }

    pub fn close_setup(&mut self, cx: &mut Context<Self>) {
        match &mut self.setup {
            // The download goes on; the mic opens the dialog again.
            Some(setup) if setup.downloading => setup.open = false,
            _ => self.setup = None,
        }
        cx.notify();
    }

    /// "Start dictating".
    pub fn start_after_setup(&mut self, cx: &mut Context<Self>) {
        if let Some(setup) = self.setup.take() {
            self.start(setup.editor, cx);
        }
    }
}

/// Downloads a model and makes it the one in use; false when the download did not complete.
pub async fn install(endpoint: &Endpoint, id: &str) -> Result<bool, &'static str> {
    let body = json!({"modelId": id});
    let path = "/api/voice/models/download".to_owned();
    let answer = call(endpoint.clone(), path, Some(body.clone()), LONG).await;
    let answer = answer.map_err(|_| {
        t("Could not download the model. Check this environment's connection and try again.")
    })?;
    if answer["cancelled"] == true {
        return Ok(false);
    }
    let models = answer["models"].as_array().map_or(&[][..], Vec::as_slice);
    let model = models.iter().find(|model| model["id"] == *id);
    let Some(model) = model.filter(|model| model["state"] == "installed") else {
        return Ok(false);
    };
    if model["active"] == true {
        return Ok(true);
    }
    let path = "/api/voice/models/select".to_owned();
    match call(endpoint.clone(), path, Some(body), SHORT).await {
        Ok(_) => Ok(true),
        Err(_) => Err(t(
            "The model downloaded, but this environment could not select it. Try again.",
        )),
    }
}
