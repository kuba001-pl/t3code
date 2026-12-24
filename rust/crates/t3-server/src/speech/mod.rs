//! Voice: speech to text, its clean-up, and reading aloud (`apps/server/src/speech`).

mod audio;
mod catalog;
mod cleanup;
mod cloud;
mod js;
mod libraries;
mod math;
mod native_model;
mod openrouter;
mod options;
mod post_processing;
mod read_aloud;
mod recognizer;
mod service;
mod store;
mod synthesis_audio;
mod synthesis_timings;
mod words;
mod worker;
pub(crate) mod worker_main;

pub(crate) use worker::COMMAND as WORKER_COMMAND;
