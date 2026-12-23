//! A Chromium that T3 starts and drives over the DevTools protocol, with the behaviour
//! `playwright-core` gives the Node server: waits before actions, selectors, dialogs, downloads
//! and navigation. What runs inside pages is Playwright's own script.

mod chromium;
mod connection;
mod dom;
mod error;
mod frames;
mod input;
mod launch;
#[cfg(test)]
mod live;
mod navigation;
mod page;

pub use chromium::{Browser, Context, ContextOptions, DownloadHandle};
pub use connection::{Connection, Session};
pub use dom::{FilePayload, Point, Rect};
pub use error::{Error, Kind, Result};
pub use frames::{Lifecycle, World};
pub use input::Button;
pub use launch::LaunchOptions;
pub use page::{ConsoleMessage, Dialog, FileChooser, Media, Page, PageEvent, Request, Size};
