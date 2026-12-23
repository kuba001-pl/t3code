//! The browser tools (`mcp/toolkits/preview/handlers.ts`) and how a snapshot is told to the
//! agent (`registerPreviewSnapshot` in `McpHttpServer.ts`).

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

use super::preview_tabs::own_thread;
use super::{failure, ok};
use crate::SharedState;
use crate::host::assets::store::safe_thread_segment;
use crate::host::preview::{base36, in_schema_order};
use crate::host::server_browser::broker::Call;
use crate::host::server_browser::text::{prefix, utf16_len};
use crate::mcp::schema::check_with;
use crate::mcp::string_rules::StringRules;
use crate::mcp::{Caller, ThreadCaller, ToolOutput, ToolResult};

const MAX_RECORDING_BYTES: u64 = 50 * 1024 * 1024;
const RECORDING_STOP_TIMEOUT_MS: u64 = 120_000;
const ICON_TIMEOUT_MS: u64 = 500;
const MAX_ICON_URL_CHARS: usize = 4096;

/// Runs an operation of the browser for the calling thread; the page it leaves is the call's icon.
struct Tab<'a> {
    state: &'a SharedState,
    thread: &'a ThreadCaller,
}

impl<'a> Tab<'a> {
    fn of(state: &'a SharedState, caller: &'a Caller) -> Result<Self, Value> {
        Ok(Self {
            state,
            thread: own_thread(state, caller)?,
        })
    }

    fn call(&self, operation: &'static str, input: Value, tab: Option<String>) -> Call {
        let ThreadCaller {
            thread_id,
            provider_session_id,
            ..
        } = self.thread;
        let environment = &self.state.environment_id;
        Call {
            agent: format!("{environment}\0{provider_session_id}\0{thread_id}"),
            thread: thread_id.clone(),
            operation,
            input,
            tab,
            timeout_ms: None,
            updates_current: true,
        }
    }

    async fn run(
        &self,
        operation: &'static str,
        input: Value,
        timeout_ms: Option<u64>,
    ) -> Result<(Value, Option<Value>), Value> {
        let mut input = input;
        let tab = input
            .as_object_mut()
            .and_then(|input| input.shift_remove("tabId"))
            .and_then(|tab| tab.as_str().map(str::to_owned));
        let browser = &self.state.host.browser;
        let mut call = self.call(operation, input, tab);
        call.timeout_ms = timeout_ms;
        let answer = browser.broker.invoke(browser, call).await?;
        if matches!(operation, "status" | "open" | "navigate" | "snapshot") {
            return Ok((answer.result, None));
        }
        let shown = answer.result["tabId"]
            .as_str()
            .filter(|_| operation != "evaluate")
            .map(str::to_owned)
            .or(answer.target);
        let mut status = self.call("status", json!({}), shown);
        status.timeout_ms = Some(ICON_TIMEOUT_MS);
        status.updates_current = false;
        let page = browser.broker.invoke(browser, status).await.ok();
        let icon = page
            .and_then(|page| page.result["url"].as_str().map(str::to_owned))
            .filter(|url| {
                let lower = prefix(url, 8).to_ascii_lowercase();
                (lower.starts_with("http://") || lower.starts_with("https://"))
                    && utf16_len(url) <= MAX_ICON_URL_CHARS
            })
            .map(|url| json!({"_tag": "website", "pageUrl": url}));
        Ok((answer.result, icon))
    }

    /// The operation's fields, with the icon last.
    async fn fields(
        &self,
        operation: &'static str,
        input: Value,
        timeout_ms: Option<u64>,
    ) -> Result<Value, Value> {
        let (result, icon) = self.run(operation, input, timeout_ms).await?;
        let mut fields = result.as_object().cloned().unwrap_or_default();
        if let Some(icon) = icon {
            fields.insert("toolIcon".into(), icon);
        }
        Ok(Value::Object(fields))
    }
}

pub async fn call(state: &SharedState, caller: &Caller, name: &str, args: &Value) -> ToolResult {
    if matches!(name, "preview_status" | "preview_wait_for") {
        super::delegate::thread_caller(caller, "This tool")?;
    } else {
        super::delegate::acts_as_caller(state, caller).await?;
    }
    if name == "preview_act" {
        let (action, input) = act_input(args)?;
        let timeout = input["timeoutMs"].as_u64();
        let tab = Tab::of(state, caller)?;
        return ok(tab.fields(action, input, timeout).await?);
    }
    let tab = Tab::of(state, caller)?;
    let timeout = args["timeoutMs"].as_u64();
    let input = args.clone();
    ok(match name {
        "preview_dialog" => status(tab.run("dialog", input, None).await?.0),
        "preview_status" => status(tab.run("status", input, None).await?.0),
        "preview_open" => status(open(&tab, input).await?),
        "preview_navigate" => status(tab.run("navigate", input, timeout).await?.0),
        "preview_resize" => tab.fields("resize", input, timeout).await?,
        "preview_set_appearance" => tab.fields("setColorScheme", input, None).await?,
        "preview_wait_for" => tab.fields("waitFor", input, timeout).await?,
        "preview_evaluate" => {
            let (value, icon) = tab.run("evaluate", input, None).await?;
            icon.map_or_else(
                || json!({"value": value}),
                |icon| json!({"toolIcon": icon, "value": value}),
            )
        }
        "preview_recording_start" => {
            let (mut status, icon) = tab.run("recordingStart", input, None).await?;
            status["maxSizeBytes"] = json!(MAX_RECORDING_BYTES);
            if let Some(icon) = icon {
                status["toolIcon"] = icon;
            }
            status
        }
        "preview_recording_stop" => {
            let mut input = input;
            input["transferToEnvironment"] = json!(true);
            let (artifact, icon) = tab
                .run("recordingStop", input, Some(RECORDING_STOP_TIMEOUT_MS))
                .await?;
            let folder = state.config.attachments_dir();
            let mut artifact = claim_recording(&folder, &tab.thread.thread_id, artifact)
                .ok_or_else(|| {
                    json!({
                        "_tag": "PreviewAutomationRecordingTransferError",
                        "message": "Preview recording could not be saved to the agent environment.",
                    })
                })?;
            if let Some(icon) = icon {
                artifact["toolIcon"] = icon;
            }
            artifact
        }
        other => {
            return Err(failure(
                "orchestration_error",
                &format!("{other} is not a browser tool."),
            ));
        }
    })
}

pub(super) async fn close(state: &SharedState, caller: &Caller, tab: &str) -> Result<(), Value> {
    let call = Tab::of(state, caller)?.call("close", json!({}), Some(tab.to_owned()));
    let browser = &state.host.browser;
    browser.broker.invoke(browser, call).await.map(|_| ())
}

/// `PreviewAutomationStatus` as its schema encodes it.
fn status(mut status: Value) -> Value {
    in_schema_order(
        &mut status,
        &[
            "available",
            "visible",
            "notVisibleReason",
            "tabId",
            "url",
            "title",
            "loading",
            "loadError",
            "control",
            "dialog",
            "viewportSetting",
            "viewport",
            "fileChooser",
            "downloads",
            "tabs",
            "profiles",
            "defaultProfileId",
        ],
    );
    status
}

/// Models often pass a dev server as both `url` and `target`; the target knows the environment.
async fn open(tab: &Tab<'_>, mut input: Value) -> Result<Value, Value> {
    let fields = input.as_object_mut().expect("tool arguments are an object");
    let target = fields.shift_remove("target");
    if target.is_some() {
        fields.shift_remove("url");
    }
    if let Some(open) = fields.get("open").or_else(|| fields.get("show")).cloned() {
        fields.insert("open".into(), open.clone());
        fields.insert("show".into(), open);
    }
    fields
        .entry("reuseExistingTab")
        .or_insert_with(|| json!(true));
    let opened = tab.fields("open", input, None).await?;
    let (Some(target), Some(id)) = (target, opened["tabId"].as_str()) else {
        return Ok(opened);
    };
    tab.fields("navigate", json!({"target": target, "tabId": id}), None)
        .await
}

fn invalid(message: &str) -> Value {
    failure("invalid_request", message)
}

/// The strict input of a page action, from the one flat shape every action shares.
fn act_input(args: &Value) -> Result<(&'static str, Value), Value> {
    let name = args["action"].as_str().unwrap_or_default();
    let (action, keys): (&'static str, &[&str]) = match name {
        "click" => (
            "click",
            &[
                "tabId",
                "selector",
                "locator",
                "x",
                "y",
                "timeoutMs",
                "button",
                "clickCount",
            ],
        ),
        "hover" => (
            "hover",
            &["tabId", "selector", "locator", "x", "y", "timeoutMs"],
        ),
        "select" => (
            "select",
            &["tabId", "selector", "locator", "values", "timeoutMs"],
        ),
        "drag" => ("drag", &["tabId", "source", "target", "timeoutMs"]),
        "upload" => (
            "upload",
            &["tabId", "paths", "selector", "locator", "timeoutMs"],
        ),
        "type" => (
            "type",
            &["tabId", "text", "selector", "locator", "clear", "timeoutMs"],
        ),
        "press" => ("press", &["tabId", "key", "modifiers"]),
        "scroll" => (
            "scroll",
            &["tabId", "deltaX", "deltaY", "selector", "locator"],
        ),
        other => return Err(invalid(&format!("{other} is not a page action."))),
    };
    if action != "press" && args.get("modifiers").is_some() {
        return Err(invalid(&format!(
            "{action} does not take modifiers; only press does."
        )));
    }
    let input: Map<String, Value> = keys
        .iter()
        .filter_map(|key| Some(((*key).to_owned(), args.get(*key)?.clone())))
        .collect();
    let given = |key: &str| input.contains_key(key);
    let schema = json!({
        "properties": {
            "key": {"type": "string", "minLength": 1},
            "text": {"type": "string"},
            "source": {"type": "string"},
            "target": {"type": "string"},
            "values": {"type": "array", "maxItems": 100, "items": {"type": "string"}},
            "paths": {
                "type": "array",
                "maxItems": 20,
                "items": {"type": "string", "minLength": 1},
            },
            "timeoutMs": {"type": "integer", "exclusiveMinimum": 0, "maximum": 60_000},
            "clickCount": {"type": "integer", "minimum": 1, "maximum": 3},
        },
        "required": match action {
            "select" => json!(["values"]),
            "drag" => json!(["source", "target"]),
            "upload" => json!(["paths"]),
            "type" => json!(["text"]),
            "press" => json!(["key"]),
            _ => json!([]),
        },
    });
    let checked: Map<String, Value> = input
        .iter()
        .filter(|(key, _)| schema["properties"].get(*key).is_some())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let rules = StringRules {
        between: std::iter::once("[\"clickCount\"]".to_owned()).collect(),
        ..StringRules::default()
    };
    // Decoding stops at the first problem: its message and where it is.
    check_with(&schema, &checked, &rules).map_err(|issues| {
        let first: Vec<&str> = issues.lines().take(2).collect();
        invalid(&first.join("\n"))
    })?;
    if let Some(key) = input.get("key").and_then(Value::as_str)
        && key != " "
        && key.trim() != key
    {
        return Err(invalid(
            "Expected a string with no leading or trailing whitespace\n  at [\"key\"]",
        ));
    }
    let named = usize::from(given("selector")) + usize::from(given("locator"));
    let problem = match action {
        "click" | "hover" if given("x") != given("y") => Some("Coordinates require both x and y."),
        "click" | "hover" if named + usize::from(given("x")) != 1 => {
            Some("Provide exactly one target.")
        }
        "select" if named != 1 => Some("Provide exactly one of selector or locator."),
        "upload" | "type" | "scroll" if named > 1 => {
            Some("Provide at most one of selector or locator.")
        }
        "scroll" if !given("deltaX") && !given("deltaY") => Some("Provide deltaX or deltaY."),
        _ => None,
    };
    match problem {
        Some(problem) => Err(invalid(problem)),
        None => Ok((action, Value::Object(input))),
    }
}

/// What a tool's arguments must hold together, beyond each one's own rules.
pub fn refine(name: &str, args: &Map<String, Value>) -> Result<(), String> {
    let given = |key: &str| args.get(key).is_some_and(|value| !value.is_null());
    let problem = match name {
        "preview_navigate" if given("url") == given("target") => {
            "Provide exactly one of url or target.".to_owned()
        }
        "preview_wait_for" if given("selector") && given("locator") => {
            "Provide at most one of selector or locator.".into()
        }
        "preview_wait_for"
            if !["selector", "locator", "text", "urlIncludes"]
                .into_iter()
                .any(given) =>
        {
            "Provide at least one wait condition.".into()
        }
        "preview_resize" => return resize_problem(args).map_or(Ok(()), Err),
        _ => return Ok(()),
    };
    Err(problem)
}

const MAX_VIEWPORT_AREA: u64 = 8_294_400;

fn resize_problem(args: &Map<String, Value>) -> Option<String> {
    let given = |key: &str| args.get(key).is_some_and(|value| !value.is_null());
    let (preset, width, height) = (given("preset"), given("width"), given("height"));
    let turned = given("orientation");
    if width != height {
        return Some("Custom dimensions require both width and height.".into());
    }
    match args.get("mode").and_then(Value::as_str) {
        Some("fill") => {
            return (preset || width || turned)
                .then(|| "Fill mode does not accept a preset, dimensions, or orientation.".into());
        }
        Some("freeform") if !width || preset || turned => {
            return Some(
                "Freeform mode requires width and height and does not accept a preset or orientation."
                    .into(),
            );
        }
        Some("preset") if !preset || width => {
            return Some(
                "Preset mode requires a preset and does not accept custom dimensions.".into(),
            );
        }
        _ => {}
    }
    let side = |key: &str| args.get(key).and_then(Value::as_u64).unwrap_or_default();
    (side("width") * side("height") > MAX_VIEWPORT_AREA)
        .then(|| format!("Custom viewport area must not exceed {MAX_VIEWPORT_AREA} pixels."))
}

/// `claimPreviewRecording`: the finished video becomes an attachment of the thread.
fn claim_recording(folder: &Path, thread: &str, mut artifact: Value) -> Option<Value> {
    let pending = artifact
        .as_object_mut()?
        .shift_remove("uploadedAttachmentId")?;
    let rest = pending.as_str()?.strip_prefix("pending-")?;
    let extension = rest.rsplit_once('-')?.1;
    let id = format!("{}-{rest}", safe_thread_segment(thread)?);
    let from = folder.join(format!("{}.{extension}", pending.as_str()?));
    let to = folder.join(format!("{id}.{extension}"));
    let size = artifact["sizeBytes"].as_u64()?;
    let whole = |path: &Path| {
        let info = std::fs::metadata(path)?;
        Ok::<_, std::io::Error>(
            info.is_file() && info.len() == size && size > 0 && size <= MAX_RECORDING_BYTES,
        )
    };
    match whole(&from) {
        Ok(true) => std::fs::rename(&from, &to).ok()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            whole(&to).ok().filter(|whole| *whole)?;
        }
        _ => return None,
    }
    artifact["id"] = json!(id);
    artifact["path"] = json!(to);
    Some(artifact)
}

pub async fn snapshot(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    super::delegate::thread_caller(caller, "This tool")?;
    let mut input = args.clone();
    let fields = input.as_object_mut().expect("tool arguments are an object");
    let mut flag = |key: &str| fields.shift_remove(key).is_some_and(|value| value == true);
    let (with_image, save) = (flag("includeImage"), flag("save"));
    if save {
        fields.insert("fullScreenshot".into(), json!(true));
    }
    if !with_image && !save {
        fields.insert("pixelsRequired".into(), json!(false));
    }
    let tab = Tab::of(state, caller)?;
    let mut page = tab.run("snapshot", input, None).await?.0;
    in_schema_order(&mut page, &["url", "title", "loading", "loadError"]);
    let page = page.as_object_mut().expect("a snapshot is an object");
    let screenshot = page.shift_remove("screenshot").unwrap_or_default();
    let full = page.shift_remove("fullScreenshot");
    let url = page["url"].as_str().unwrap_or_default().to_owned();
    let image = screenshot["data"]
        .as_str()
        .filter(|data| !data.is_empty() && (with_image || save))
        .map(str::to_owned);
    if (with_image || save) && image.is_none() {
        return Err(invalid(
            "Preview snapshot did not contain requested PNG pixels.",
        ));
    }
    let short_url = cut(&url, MAX_IDENTIFIER_CHARS);
    let mut saved = None;
    if let Some(image) = image.as_ref().filter(|_| save) {
        let picture = full
            .as_ref()
            .and_then(|full| full["data"].as_str())
            .unwrap_or(image);
        let folder = state.config.state_dir.join("browser-artifacts");
        let path = save_screenshot(&folder, &url, picture).await?;
        if !with_image {
            let told = json!({"url": short_url, "screenshotPath": path});
            return Ok(ToolOutput::Blocks {
                content: vec![json!({"type": "text", "text": told.to_string()})],
                structured: told,
            });
        }
        saved = Some(path);
    }
    page.insert(
        "screenshot".into(),
        json!({
            "mimeType": "image/png",
            "width": screenshot["width"],
            "height": screenshot["height"],
        }),
    );
    if let Some(path) = saved {
        page.insert("screenshotPath".into(), json!(path));
    }
    let (mut told, text, omitted) = bounded(std::mem::take(page));
    let mut content = vec![
        json!({"type": "text", "text": json!({"url": short_url}).to_string()}),
        json!({"type": "text", "text": text}),
    ];
    if !omitted.is_empty() {
        content.push(json!({
            "type": "text",
            "text": format!("Snapshot text was bounded. Omitted: {}.", omitted.join("; ")),
        }));
        told["omitted"] = json!(omitted);
    }
    if let Some(image) = image.filter(|_| with_image) {
        content.push(json!({"type": "image", "data": image, "mimeType": "image/png"}));
    }
    Ok(ToolOutput::Blocks {
        content,
        structured: told,
    })
}

const MAX_SITE_CHARS: usize = 40;

fn site_slug(url: &str) -> String {
    let host = url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default();
    let words: Vec<&str> = host
        .split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .filter(|word| !word.is_empty())
        .collect();
    let mut slug = words.join("-");
    slug.truncate(MAX_SITE_CHARS);
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() { "site" } else { slug }.to_owned()
}

async fn save_screenshot(folder: &Path, url: &str, picture: &str) -> Result<String, Value> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let unique = uuid::Uuid::new_v4().to_string();
    let path = folder.join(format!(
        "browser-screenshot-{}-{}-{}.png",
        site_slug(url),
        base36(now.as_millis() as u64),
        &unique[..8],
    ));
    let shown = path.to_string_lossy().into_owned();
    let written = async {
        let bytes = STANDARD.decode(picture).map_err(std::io::Error::other)?;
        tokio::fs::create_dir_all(folder).await?;
        tokio::fs::write(&path, bytes).await
    };
    match written.await {
        Ok(()) => Ok(shown),
        Err(_) => Err(json!({
            "_tag": "PreviewScreenshotSaveError",
            "message": format!("Could not save preview screenshot to {shown}."),
        })),
    }
}

const MAX_TEXT_BYTES: usize = 20_000;
const MAX_VISIBLE_CHARS: usize = 8_000;
const MAX_TREE_CHARS: usize = 20_000;
/// Page text and the tree both shrink to this before either drops below it.
const FLOOR_CHARS: usize = 2_000;
const MAX_LOG_ENTRIES: usize = 40;
const MAX_LOG_CHARS: usize = 500;
const MAX_IDENTIFIER_CHARS: usize = 2_048;

fn cut(text: &str, max: usize) -> String {
    if utf16_len(text) <= max {
        return text.to_owned();
    }
    format!("{}…", prefix(text, max))
}

fn halve(chars: usize) -> usize {
    if chars > FLOOR_CHARS {
        FLOOR_CHARS.max(chars / 2)
    } else {
        chars / 2
    }
}

/// `boundSnapshotMetadata`: agents spill larger results to files and lose the locators in them.
fn bounded(mut page: Map<String, Value>) -> (Value, String, Vec<String>) {
    let mut omitted = Vec::new();
    let tree = page.shift_remove("accessibilityTree");
    let tree = tree.map(|tree| {
        if !tree.is_string() {
            omitted.push("accessibilityTree (use preview_evaluate)".to_owned());
        }
        tree
    });
    let tree = tree.as_ref().and_then(Value::as_str);
    let visible = page["visibleText"].as_str().unwrap_or_default().to_owned();
    if ["url", "title"]
        .iter()
        .any(|key| utf16_len(page[*key].as_str().unwrap_or_default()) > MAX_IDENTIFIER_CHARS)
    {
        omitted.push(format!(
            "url or title after {MAX_IDENTIFIER_CHARS} characters"
        ));
    }
    for key in ["url", "title"] {
        let short = cut(page[key].as_str().unwrap_or_default(), MAX_IDENTIFIER_CHARS);
        page[key] = json!(short);
    }
    let mut kept = std::collections::HashMap::new();
    for (key, label) in [
        ("consoleEntries", "console entries"),
        ("networkEntries", "network entries"),
        ("actionTimeline", "action timeline entries"),
    ] {
        let entries = page.get_mut(key).and_then(Value::as_array_mut);
        let Some(entries) = entries else { continue };
        if entries.len() > MAX_LOG_ENTRIES {
            let older = entries.len() - MAX_LOG_ENTRIES;
            omitted.push(format!("{older} older {label}"));
            entries.drain(..older);
        }
        let mut long = false;
        for text in entries
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .flat_map(Map::values_mut)
        {
            if let Some(whole) = text
                .as_str()
                .filter(|text| utf16_len(text) > MAX_LOG_CHARS)
                .map(|text| cut(text, MAX_LOG_CHARS))
            {
                long = true;
                *text = json!(whole);
            }
        }
        if long {
            omitted.push(format!("{label} text after {MAX_LOG_CHARS} characters"));
        }
        kept.insert(key, entries.len());
    }

    let visible_len = utf16_len(&visible);
    let tree_len = tree.map_or(0, utf16_len);
    let mut visible_chars = visible_len.min(MAX_VISIBLE_CHARS);
    let mut tree_chars = tree_len.min(MAX_TREE_CHARS);
    page["visibleText"] = json!(cut(&visible, visible_chars));
    if let Some(tree) = tree {
        page.insert("accessibilityTree".into(), json!(cut(tree, tree_chars)));
    }
    let mut page = Value::Object(page);
    let mut text = page.to_string();
    const LOGS: [&str; 3] = ["actionTimeline", "networkEntries", "consoleEntries"];
    while text.len() > MAX_TEXT_BYTES {
        // Logs go first, oldest first; the tree goes last, as it holds the locators.
        let log = LOGS
            .into_iter()
            .find(|key| page[*key].as_array().is_some_and(|log| !log.is_empty()));
        if let Some(entries) = log.and_then(|key| page[key].as_array_mut()) {
            let keep = entries.len() / 2;
            entries.drain(..entries.len() - keep);
        } else if visible_chars > FLOOR_CHARS || (tree_chars <= FLOOR_CHARS && visible_chars > 0) {
            visible_chars = halve(visible_chars);
            page["visibleText"] = json!(cut(&visible, visible_chars));
        } else if let Some(tree) = tree.filter(|_| tree_chars > 0) {
            tree_chars = halve(tree_chars);
            page["accessibilityTree"] = json!(cut(tree, tree_chars));
        } else {
            break;
        }
        text = page.to_string();
    }
    if visible_chars < visible_len {
        omitted.push(format!(
            "visibleText after {visible_chars} characters (use preview_evaluate for more)"
        ));
    }
    if tree_chars < tree_len {
        omitted.push(format!("accessibilityTree after {tree_chars} characters"));
    }
    for key in LOGS {
        let (now, had) = (
            page[key].as_array().map_or(0, Vec::len),
            kept.get(key).copied().unwrap_or_default(),
        );
        if now < had {
            omitted.push(format!("{} of {had} {key}", had - now));
        }
    }
    (page, text, omitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_page_keeps_its_tree_longest() {
        let log = json!({"text": "é".repeat(600)});
        let page = json!({
            "url": "https://example.test/",
            "title": "Page",
            "visibleText": "v".repeat(9_000),
            "accessibilityTree": "😀".repeat(9_000),
            "consoleEntries": vec![log; 45],
            "networkEntries": [],
            "actionTimeline": [],
        });
        let (told, text, omitted) = bounded(page.as_object().cloned().unwrap());
        assert!(text.len() <= MAX_TEXT_BYTES);
        assert_eq!(told["consoleEntries"], json!([]));
        assert_eq!(told["visibleText"], format!("{}…", "v".repeat(2_000)));
        assert_eq!(
            omitted,
            [
                "5 older console entries",
                "console entries text after 500 characters",
                "visibleText after 2000 characters (use preview_evaluate for more)",
                "accessibilityTree after 9000 characters",
                "40 of 40 consoleEntries",
            ]
        );
    }

    #[test]
    fn page_actions_take_only_their_own_arguments() {
        let problem = |args: Value| {
            act_input(&args).map_or_else(|error| error["message"].clone(), |(_, input)| input)
        };
        assert_eq!(
            problem(json!({"action": "click", "x": 1})),
            "Coordinates require both x and y."
        );
        assert_eq!(
            problem(json!({"action": "click", "locator": "a", "clickCount": 4})),
            "Expected a value between 1 and 3\n  at [\"clickCount\"]"
        );
        assert_eq!(
            problem(json!({"action": "scroll", "modifiers": ["Alt"], "deltaY": 1})),
            "scroll does not take modifiers; only press does."
        );
        assert_eq!(
            problem(json!({"action": "press", "key": " ", "timeoutMs": 5})),
            json!({"key": " "})
        );
    }
}
