//! Voice: speech to text, its clean-up, and reading aloud (`apps/server/src/speech`).

mod aligner;
mod audio;
mod catalog;
mod cleanup;
mod cloud;
pub(crate) mod http;
mod js;
mod libraries;
mod local;
mod local_catalog;
mod math;
mod native_model;
mod openrouter;
mod options;
mod post_processing;
mod read_aloud;
mod recognizer;
mod service;
mod store;
mod stream;
mod synthesis_audio;
mod synthesis_streams;
mod synthesis_timings;
mod synthesis_worker;
mod words;
mod worker;
pub(crate) mod worker_main;

pub(crate) use worker::COMMAND as WORKER_COMMAND;

use std::sync::Arc;

use crate::config::ServerConfig;
use crate::host::settings::SettingsStore;

pub(crate) use libraries::can_transcribe;

/// Everything `/api/voice` offers.
pub(crate) struct Speech {
    service: service::SpeechService,
    cloud: Arc<cloud::CloudSpeech>,
    sign_in: openrouter::OpenRouterSignIn,
    math: math::MathSpeech,
    local: local::LocalSpeech,
    streams: synthesis_streams::SpeechStreams,
}

impl Speech {
    pub fn new(config: &ServerConfig, settings: Arc<SettingsStore>) -> Self {
        let service = service::SpeechService::new(&config.state_dir);
        let cloud = Arc::new(cloud::CloudSpeech::new(settings));
        let local = local::LocalSpeech::new(&config.state_dir, service.store().clone());
        Self {
            sign_in: openrouter::OpenRouterSignIn::new(cloud.clone()),
            math: math::MathSpeech::default(),
            streams: synthesis_streams::SpeechStreams::new(cloud.clone(), local.clone()),
            service,
            cloud,
            local,
        }
    }

    pub fn start(&self) {
        self.service.start();
    }

    /// Stops every worker, so that none outlives the server.
    pub async fn close(&self) {
        self.streams.close();
        tokio::join!(self.service.close(), self.local.close(), self.math.close());
    }
}
