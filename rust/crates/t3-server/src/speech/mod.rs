//! Voice: speech to text, its clean-up, and reading aloud (`apps/server/src/speech`).

mod audio;
mod catalog;
mod cleanup;
mod js;
mod libraries;
mod native_model;
mod options;
mod recognizer;
mod service;
mod store;
mod words;
mod worker;
pub(crate) mod worker_main;

pub(crate) use worker::COMMAND as WORKER_COMMAND;
