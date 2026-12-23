//! HTML pages an agent shows in its thread (`htmlRender/HtmlRender.ts`): checks and prepares a
//! page, screenshots it for the agent, and publishes it as an attachment with its height at
//! several widths.

mod chrome;
mod page;
mod proxy;

use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

use self::chrome::{Capture, Document, Launch};
use crate::SharedState;
use crate::browser;
use crate::host::assets::store;
use crate::host::server_browser::contexts::sandbox_disabled;
use crate::host::server_browser::failure::Failure;
use crate::orchestration::wire::{js_trim, utf16_slice};

const MIB: u64 = 1024 * 1024;
pub const MAX_PAGE_BYTES: u64 = 25 * MIB;
const COLUMN_WIDTH: u32 = 728;
const MAX_TITLE_UNITS: usize = 200;
const MEASURE_WIDTHS: [u32; 9] = [320, 375, 430, 520, 640, 728, 860, 1000, 1144];
const MEASURE_TIMEOUT: Duration = Duration::from_secs(6);

static BROWSERS: Semaphore = Semaphore::const_new(2);

pub enum Error {
    /// A length in the page that follows the frame's height.
    ViewportHeight(String),
    LocalImagesDenied(Vec<String>),
    ImagesNotFound(Vec<String>),
    ImageTooLarge(String, u64),
    PageTooLarge(u64),
    NotStored,
    Browser {
        reason: String,
        /// What a browser that went away had written to stderr.
        output: Option<String>,
    },
    /// The browser is missing, or the host cannot run it.
    Host(Failure),
}

/// `toFixed(1)` of a size in MiB.
#[allow(clippy::cast_precision_loss)]
pub fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / MIB as f64)
}

impl Error {
    /// The code and message an agent is told.
    pub fn told(&self) -> (&'static str, String) {
        const INVALID: &str = "invalid_request";
        const BROKEN: &str = "orchestration_error";
        match self {
            Self::ViewportHeight(found) => (
                INVALID,
                format!(
                    "The page uses a viewport height unit ({found}). The frame grows to fit the page, so a size that follows the viewport makes it grow again and again. Let content set the height, or use fixed pixel heights."
                ),
            ),
            Self::LocalImagesDenied(paths) => (
                "capability_denied",
                format!(
                    "Embed these images as data: URIs instead of local paths: {}. Only full-access threads may pass a local image path.",
                    paths.join(", ")
                ),
            ),
            Self::ImagesNotFound(paths) => (
                INVALID,
                format!(
                    "These local images could not be read: {}. Use absolute paths to existing image files, or remove them.",
                    paths.join(", ")
                ),
            ),
            Self::ImageTooLarge(path, size) => (
                INVALID,
                format!(
                    "{path} is {}; each local image must be at most 10.0 MiB.",
                    mib(*size)
                ),
            ),
            Self::PageTooLarge(size) => (
                INVALID,
                format!(
                    "With its images inlined the page is {}; the limit is {}. Use smaller images.",
                    mib(*size),
                    mib(MAX_PAGE_BYTES)
                ),
            ),
            Self::NotStored => (BROKEN, "The HTML render could not be saved.".into()),
            Self::Browser { reason, .. } => (
                BROKEN,
                format!("Headless Chrome could not render the page: {reason}."),
            ),
            Self::Host(failure) => (BROKEN, failure.message()),
        }
    }
}

fn themes() -> Value {
    serde_json::from_str(include_str!("../../assets/html-render/themes.json")).expect("themes")
}

fn fragment(theme: &Value) -> String {
    format!(
        "#t3-theme={}",
        crate::auth::encode_uri_component(&theme.to_string())
    )
}

/// T3's theme for `appearance`, in the colours of whoever last looked at the thread.
fn viewer_theme(appearance: &str, viewer: Option<&Value>) -> Value {
    let mut theme = themes()[appearance].take();
    if let Some(viewer) = viewer.filter(|viewer| viewer["appearance"] == appearance)
        && let Some(variables) = theme["variables"].as_object_mut()
    {
        for (name, value) in variables {
            let fixed = name == "--radius" || name.starts_with("--font-");
            if let Some(own) = viewer["colors"].get(name).filter(|_| !fixed) {
                *value = own.clone();
            }
        }
    }
    theme
}

fn launch(executable: &Path) -> Launch {
    Launch {
        executable: executable.to_owned(),
        sandbox: !sandbox_disabled(),
    }
}

/// The host's part in a browser that would not stay up, when it has one.
async fn diagnosed(state: &SharedState, executable: &Path, error: Error) -> Error {
    let Error::Browser {
        output: Some(output),
        ..
    } = &error
    else {
        return error;
    };
    let told = browser::Error::other(output.clone());
    match state.host.browser.diagnose(executable, told).await {
        Failure::Browser(_) => error,
        host => Error::Host(host),
    }
}

pub struct Preview {
    pub width: u32,
    pub capture: Capture,
    pub missing_images: Vec<String>,
}

pub async fn preview(
    state: &SharedState,
    thread_id: &str,
    source: &str,
    local_images: bool,
    width: Option<f64>,
    appearance: Option<&str>,
) -> Result<Preview, Error> {
    let width = width.unwrap_or(f64::from(COLUMN_WIDTH)).round();
    let width = width.clamp(240.0, 1600.0) as u32;
    let viewer = state.host.preview_theme(thread_id);
    let appearance = appearance
        .or_else(|| viewer.as_ref()?["appearance"].as_str())
        .unwrap_or("dark")
        .to_owned();
    page::reject_viewport_height(source)?;
    let inlined = page::inline_local_images(&page::inject_bootstrap(source), local_images).await?;
    let executable = state.host.browser.installer.executable().await;
    let executable = executable.map_err(Error::Host)?;
    let document = Document {
        html: inlined.html,
        fragment: fragment(&viewer_theme(&appearance, viewer.as_ref())),
    };
    let _turn = BROWSERS.acquire().await.expect("never closed");
    let captured = chrome::capture(&launch(&executable), document, width, &appearance).await;
    match captured {
        Ok(capture) => Ok(Preview {
            width,
            capture,
            missing_images: inlined.missing,
        }),
        Err(error) => Err(diagnosed(state, &executable, error).await),
    }
}

/// The page's height at each width, or nothing when no browser can tell.
async fn measure(state: &SharedState, html: String) -> Option<Vec<Value>> {
    let executable = state.host.browser.installer.installed()?;
    let document = Document {
        html,
        fragment: fragment(&themes()["dark"]),
    };
    let measured = tokio::time::timeout(MEASURE_TIMEOUT, async {
        let _turn = BROWSERS.acquire().await.expect("never closed");
        let launch = launch(&executable);
        chrome::measure(&launch, document, &MEASURE_WIDTHS, MEASURE_TIMEOUT).await
    })
    .await;
    let error = match measured {
        Ok(Ok(heights)) => {
            let heights = MEASURE_WIDTHS
                .iter()
                .filter_map(|width| Some(json!([width, heights.get(width)?])));
            return Some(heights.collect());
        }
        Ok(Err(error)) => diagnosed(state, &executable, error).await.told().1,
        Err(_) => "No browser was free in time.".into(),
    };
    eprintln!("Could not measure an HTML render; publishing it without heights. {error}");
    None
}

/// Removes a page whose publishing was given up.
struct Unpublished(Option<std::path::PathBuf>);

impl Drop for Unpublished {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Stores the page and returns the reference clients show it by.
pub async fn publish(
    state: &SharedState,
    thread_id: &str,
    source: &str,
    local_images: bool,
    title: &str,
    height: f64,
) -> Result<Value, Error> {
    page::reject_viewport_height(source)?;
    let inlined = page::inline_local_images(&page::inject_bootstrap(source), local_images).await?;
    if !inlined.missing.is_empty() {
        return Err(Error::ImagesNotFound(inlined.missing));
    }
    // The `-html` ending makes the asset route serve it as a sandboxed document.
    let id = store::create_id(thread_id, Some("html")).ok_or(Error::NotStored)?;
    let path = state.config.attachments_dir().join(format!("{id}.html"));
    let mut unpublished = Unpublished(Some(path.clone()));
    tokio::fs::write(&path, &inlined.html)
        .await
        .map_err(|_| Error::NotStored)?;
    let title = utf16_slice(js_trim(title), 0, MAX_TITLE_UNITS);
    let mut reference = Map::new();
    reference.insert("attachmentId".into(), json!(id));
    let title = if title.is_empty() { "HTML" } else { &title };
    reference.insert("title".into(), json!(title));
    let height = height.round().clamp(80.0, 2000.0) as u32;
    reference.insert("height".into(), json!(height));
    if let Some(heights) = measure(state, inlined.html).await {
        reference.insert("heights".into(), Value::from(heights));
    }
    unpublished.0 = None;
    Ok(Value::Object(reference))
}
