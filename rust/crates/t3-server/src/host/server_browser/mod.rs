//! The browser this server runs for agents (`apps/server/src/preview/ServerBrowser*.ts`).

pub mod contexts;
pub mod control;
pub mod failure;
pub mod host_check;
pub mod install;
pub mod text;

use std::sync::{Mutex, MutexGuard, PoisonError};

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}
