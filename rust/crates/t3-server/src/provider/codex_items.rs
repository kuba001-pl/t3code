//! How Codex's tool calls present themselves (`CodexToolPresentation.ts`), and the images a turn
//! generates, which its final answer shows (`projectGeneratedImages`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::claude_adapter::{mcp_http_url, mcp_parts_presentation, mcp_text};
use super::codex_adapter::CodexTurn;
use crate::guest::{destination_host_path, image_sources};
use crate::orchestration::sink::Event;

const MAX_URL: usize = 4_096;
const MAX_KEY: usize = 512;

fn text(value: &Value) -> Option<String> {
    mcp_text(value, 160)
}

/// `normalizedImageUrl`.
fn image_url(value: &Value) -> Option<String> {
    let text = value
        .as_str()
        .filter(|text| text.encode_utf16().count() <= MAX_URL)?;
    let url = url::Url::parse(text).ok()?;
    matches!(url.scheme(), "http" | "https" | "data").then(|| url.to_string())
}

fn themed_logo(records: [&Value; 3]) -> Option<Value> {
    records.into_iter().find_map(|record| {
        let mut icon = json!({"_tag": "themed-logo", "logoUrl": image_url(&record["logoUrl"])?});
        let dark = if record["logoUrlDark"].is_null() {
            &record["logoDarkUrl"]
        } else {
            &record["logoUrlDark"]
        };
        if let Some(dark) = image_url(dark) {
            icon["logoUrlDark"] = json!(dark);
        }
        Some(icon)
    })
}

fn browser_name(value: &Value) -> Option<String> {
    let name = text(value)?;
    let lower = name.to_lowercase();
    let known = if lower.contains("chrome") || lower == "chromium" {
        "Chrome"
    } else if lower.contains("edge") {
        "Microsoft Edge"
    } else if lower.contains("firefox") {
        "Firefox"
    } else if lower.contains("safari") {
        "Safari"
    } else if lower.contains("arc") {
        "Arc"
    } else if lower == "iab" || lower.contains("in-app") {
        "Browser"
    } else {
        return Some(name);
    };
    Some(known.to_owned())
}

fn native_app(app: &Value) -> Option<Value> {
    match app["kind"].as_str()? {
        "appId" => {
            let id = app["appId"].as_str()?.trim();
            let plain = id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
            (!id.is_empty() && id.len() <= MAX_KEY && plain)
                .then(|| json!({"_tag": "app-id", "appId": id}))
        }
        "displayName" => text(&app["displayName"])
            .map(|name| json!({"_tag": "display-name", "displayName": name})),
        _ => None,
    }
}

fn app_name(id: &str) -> Option<&'static str> {
    Some(match id.to_lowercase().as_str() {
        "com.apple.finder" => "Finder",
        "com.apple.safari" => "Safari",
        "com.google.chrome" => "Chrome",
        "com.microsoft.edgemac" => "Microsoft Edge",
        "org.mozilla.firefox" => "Firefox",
        "company.thebrowser.browser" => "Arc",
        _ => return None,
    })
}

fn app_key(id: &str) -> String {
    let key = format!("native-app:{}", id.to_lowercase());
    if key.len() <= MAX_KEY {
        return key;
    }
    let digest = Sha256::digest(key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{}:{digest}", &key[..MAX_KEY - digest.len() - 1])
}

fn browser_presentation(item: &Value, metadata: &Value, logo: Option<Value>) -> Value {
    let surface = &metadata["codex/toolSurface"];
    let null = Value::Null;
    let tab = surface["openTabs"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|tab| mcp_http_url(&tab["url"]).is_some())
        .unwrap_or(&null);
    let page = [
        (&surface["screenshot"], "pageUrl"),
        (&metadata["browser_use"], "url"),
        (tab, "url"),
    ]
    .into_iter()
    .find_map(|(record, key)| Some((record, mcp_http_url(&record[key])?)));
    let name = browser_name(&item["appContext"]["appName"])
        .or_else(|| browser_name(&surface["browserFamily"]))
        .or_else(|| browser_name(&surface["backend"]))
        .unwrap_or_else(|| "Browser".to_owned());
    let native = match name.as_str() {
        "Chrome" => Some("Google Chrome"),
        "Microsoft Edge" | "Firefox" | "Safari" | "Arc" => Some(name.as_str()),
        _ => None,
    };
    let icon = logo.or_else(|| {
        native.map(|name| {
            json!({"_tag": "native-app", "app": {"_tag": "display-name", "displayName": name}})
        })
    });
    let mut presentation = json!({"toolSurface": "browser"});
    if let Some((record, page_url)) = page {
        let mut website = json!({"_tag": "website", "pageUrl": page_url});
        for (key, names) in [
            ("faviconUrl", ["faviconUrl", "favIconUrl"]),
            ("faviconUrlDark", ["faviconUrlDark", "favIconUrlDark"]),
        ] {
            let value = names
                .into_iter()
                .map(|name| &record[name])
                .find(|value| !value.is_null());
            if let Some(url) = value.and_then(image_url) {
                website[key] = json!(url);
            }
        }
        presentation["toolIcon"] = website;
    }
    let mut source = json!({"key": format!("browser-use:{}", name.to_lowercase()), "name": name,
        "kind": if name == "Browser" { "browser" } else { "integration" }});
    if let Some(icon) = icon {
        source["icon"] = icon;
    }
    presentation["toolSource"] = source;
    presentation
}

fn computer_presentation(item: &Value, metadata: &Value, logo: Option<Value>) -> Value {
    let app = native_app(&metadata["codex/toolSurface"]["app"]);
    let args = &item["arguments"];
    let id = app.as_ref().and_then(|app| app["appId"].as_str());
    let shown = app.as_ref().and_then(|app| app["displayName"].as_str());
    let name = [
        &item["appContext"]["appName"],
        &args["appName"],
        &args["application"],
        &args["app"],
    ]
    .into_iter()
    .find_map(text)
    .or_else(|| shown.map(str::to_owned))
    .or_else(|| id.and_then(app_name).map(str::to_owned))
    .unwrap_or_else(|| "Computer Use".to_owned());
    let key = match (id, shown) {
        (Some(id), _) => app_key(id),
        (_, Some(name)) => format!("native-app-name:{}", name.trim().to_lowercase()),
        _ => "computer-use".to_owned(),
    };
    let native = app.map(|app| json!({"_tag": "native-app", "app": app}));
    let mut presentation = json!({"toolSurface": "computer"});
    if let Some(icon) = &native {
        presentation["toolIcon"] = icon.clone();
    }
    let mut source = json!({"key": key, "name": name, "kind": "computer"});
    if let Some(icon) = logo.or(native) {
        source["icon"] = icon;
    }
    presentation["toolSource"] = source;
    presentation
}

fn mcp_presentation(item: &Value) -> Value {
    let metadata = &item["result"]["_meta"];
    let surface = &metadata["codex/toolSurface"];
    let source = &metadata["source"];
    let app = &item["appContext"];
    let logo = themed_logo([surface, source, app]);
    match surface["kind"].as_str() {
        Some("browserUse") => return browser_presentation(item, metadata, logo),
        Some("computerUse") => return computer_presentation(item, metadata, logo),
        _ => {}
    }
    let server = if app["connectorId"].is_null() {
        &item["server"]
    } else {
        &app["connectorId"]
    };
    let logo = logo.unwrap_or(Value::Null);
    let first = |values: [Option<String>; 2]| json!(values.into_iter().flatten().next());
    mcp_parts_presentation(
        server,
        &item["tool"],
        &json!({
            "display_name": app["actionName"],
            "server_display_name": first([text(&app["appName"]), text(&source["name"])]),
            "icon_url": first([mcp_http_url(&logo["logoUrl"]), mcp_http_url(&source["logoUrl"])]),
            "icon_url_dark":
                first([mcp_http_url(&logo["logoUrlDark"]), mcp_http_url(&source["logoUrlDark"])]),
        }),
    )
}

/// `codexMcpToolOutput`.
fn mcp_output(item: &Value) -> Option<Value> {
    let result = Some(&item["result"])
        .filter(|result| !result.is_null())
        .map(super::acp_tools::mcp_result_output);
    if item["error"].is_null() {
        return result;
    }
    let mut output = json!({"error": item["error"]["message"]});
    if let Some(result) = result {
        output["result"] = result;
    }
    Some(output)
}

/// `codexDynamicToolOutput`: inline images become the blocks T3 shows.
fn dynamic_output(item: &Value) -> Option<Value> {
    static DATA_URL: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?i-u)^data:(image/[a-z0-9.+-]+);base64,([A-Za-z0-9+/=]+)$")
            .expect("a valid built-in pattern")
    });
    let Some(content) = item["contentItems"].as_array() else {
        return (item["success"] == false).then(|| json!({"success": false}));
    };
    let blocks = content.iter().map(|block| {
        let image = Some(block)
            .filter(|block| block["type"] == "inputImage")
            .and_then(|block| DATA_URL.captures(block["imageUrl"].as_str()?));
        image.map_or_else(
            || block.clone(),
            |found| json!({"type": "image", "mimeType": found[1].to_lowercase(), "data": found[2]}),
        )
    });
    Some(blocks.collect())
}

/// `projectCodexDynamicToolItem`: a tool call's row, without its `type`.
pub(crate) fn tool_fields(item: &Value, status: &str) -> Map<String, Value> {
    let mcp = item["type"] == "mcpToolCall";
    let tool = item["tool"].as_str().unwrap_or_default();
    let (name, mut fields, output) = if mcp {
        let server = item["server"].as_str().unwrap_or_default();
        (
            format!("{server}.{tool}"),
            mcp_presentation(item),
            mcp_output(item),
        )
    } else {
        let namespace = item["namespace"].as_str().map(str::trim);
        let name = match namespace.filter(|namespace| !namespace.is_empty()) {
            Some(namespace) => format!("{namespace}.{tool}"),
            None => tool.to_owned(),
        };
        (name, json!({}), dynamic_output(item))
    };
    let arguments = &item["arguments"];
    let retained = fields["title"].as_str();
    if let Some(title) = super::claude_tools::dynamic_title(&name, arguments, retained) {
        fields["title"] = json!(title);
    }
    if fields["toolSurface"].is_null() && super::claude_tools::is_computer_use(&name, arguments) {
        fields["toolSurface"] = json!("computer");
    }
    if fields["toolSurface"] == "computer" && fields["toolSource"]["kind"] != "computer" {
        fields["toolSource"] =
            json!({"key": "computer-use", "name": "Computer Use", "kind": "computer"});
    }
    let mut fields = match fields {
        Value::Object(fields) => fields,
        _ => Map::new(),
    };
    fields.retain(|_, value| !value.is_null());
    fields.insert("toolName".into(), json!(name));
    fields.insert("input".into(), arguments.clone());
    fields.insert("status".into(), json!(status));
    if let Some(output) = output {
        fields.insert("output".into(), output);
    }
    fields
}

/// `codexMcpAppResourceUri`.
fn app_uri(item: &Value) -> Option<&str> {
    [
        &item["mcpAppUi"]["resourceUri"],
        &item["mcpAppResourceUri"],
        &item["appContext"]["resourceUri"],
    ]
    .into_iter()
    .find(|uri| !uri.is_null())?
    .as_str()
    .filter(|uri| uri.starts_with("ui://"))
}

/// T3's own notification: a finished call's MCP App was read, or could not be.
pub(crate) const APP_READ: &str = "item/mcpApp/read";

/// The app a finished call shows, which only a result can fill.
pub(crate) fn readable_app(item: &Value) -> Option<&str> {
    app_uri(item)
        .filter(|_| item["type"] == "mcpToolCall")
        .filter(|_| !item["result"].is_null() && item["error"].is_null())
}

/// An app nothing shows: its document goes too.
pub(crate) fn drop_app(params: &Value) {
    if let Some(file) = params["file"].as_str() {
        let _ = std::fs::remove_file(file);
    }
}

/// A turn's image jobs (`imageTurns`).
#[derive(Default)]
pub(crate) struct ImageWork {
    /// Jobs Codex still runs, as their `imageGeneration` items.
    running: Vec<(String, Value)>,
    /// Saved images the final answer does not show yet.
    saved: Vec<(String, String)>,
    /// The last final answer: its item, text and whether it was cut off.
    pub(super) answer: Option<(String, String, bool)>,
}

impl ImageWork {
    pub(crate) fn is_pending(&self) -> bool {
        !self.running.is_empty() || !self.saved.is_empty()
    }
}

impl CodexTurn {
    /// `emitImageGenerationItem`.
    fn image_row(&mut self, id: &str, item: &Value, completed: bool) -> Vec<Event> {
        let failed = item["status"] == "failed" || !item["failure"].is_null();
        let status = match (completed, item["status"] == "cancelled") {
            (false, _) => "running",
            (true, true) => "cancelled",
            (true, false) if failed => "failed",
            (true, false) => "completed",
        };
        let mut input = Map::new();
        for (key, field) in [
            ("prompt", "revisedPrompt"),
            ("transparent_background", "transparentBackground"),
        ] {
            if !item[field].is_null() {
                input.insert(key.into(), item[field].clone());
            }
        }
        let mut extra = json!({"type": "dynamic_tool", "toolName": "image_gen.imagegen",
            "title": "Generate image", "input": input, "status": status});
        if completed {
            let mut output = json!({"status": item["status"]});
            for key in ["savedPath", "failure"] {
                if !item[key].is_null() {
                    output[key] = item[key].clone();
                }
            }
            extra["output"] = output;
        }
        self.untracked_tool(id, status, extra)
    }

    pub(crate) fn on_image_job(&mut self, id: &str, item: &Value, completed: bool) -> Vec<Event> {
        if self.interrupted {
            return Vec::new();
        }
        self.images.running.retain(|(running, _)| running != id);
        if !completed {
            self.images.running.push((id.to_owned(), item.clone()));
        } else if let Some(path) = item["savedPath"]
            .as_str()
            .filter(|path| !path.trim().is_empty())
            && item["status"] == "completed"
            && item["failure"].is_null()
        {
            self.images.saved.push((id.to_owned(), path.to_owned()));
        }
        let mut events = self.image_row(id, item, completed);
        if self.settled {
            events.extend(self.show_images());
        }
        events
    }

    /// `clearImageWork`: a turn that did not complete leaves no job running.
    pub(crate) fn cancel_images(&mut self) -> Vec<Event> {
        let running = std::mem::take(&mut self.images).running;
        running
            .into_iter()
            .flat_map(|(id, mut item)| {
                item["status"] = json!("cancelled");
                for key in ["savedPath", "failure"] {
                    item[key] = Value::Null;
                }
                self.image_row(&id, &item, true)
            })
            .collect()
    }

    /// `projectGeneratedImages`: the final answer embeds every saved image it does not show.
    pub(crate) fn show_images(&mut self) -> Vec<Event> {
        let saved = std::mem::take(&mut self.images.saved);
        let Some((first, _)) = saved.first() else {
            return Vec::new();
        };
        let fallback = format!("generated-image-message:{first}");
        let (id, text, interrupted) = self
            .images
            .answer
            .take()
            .unwrap_or_else(|| (fallback, String::new(), false));
        let paths: Vec<&str> = saved.iter().map(|(_, path)| path.as_str()).collect();
        let shown = append_embeds(&text, &paths);
        if shown == text {
            if !text.is_empty() {
                self.images.answer = Some((id, text, interrupted));
            }
            return Vec::new();
        }
        self.images.answer = Some((id.clone(), shown.clone(), interrupted));
        self.write_answer(&id, &shown, interrupted)
    }
}

fn comparable(path: &str) -> String {
    let path = path.trim();
    let windows = is_drive(path) || path.starts_with("\\\\");
    if windows {
        return path
            .trim_end_matches(['/', '\\'])
            .replace('/', "\\")
            .to_lowercase();
    }
    match path.trim_end_matches('/') {
        "" => path.to_owned(),
        trimmed => trimmed.to_owned(),
    }
}

fn is_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes.get(2).is_none_or(|b| matches!(b, b'/' | b'\\'))
}

/// `imageEmbed`: clients split `?` and `#`, decode `%` and `&` and read `\` as an escape.
fn embed(path: &str) -> String {
    let destination = if is_drive(path) {
        path.replace('\\', "/")
    } else if path.starts_with("\\\\") {
        format!("file:{}", path.replace('\\', "/"))
    } else {
        path.to_owned()
    };
    let mut escaped = String::with_capacity(destination.len());
    for c in destination.chars() {
        match c {
            '%' | '?' | '#' | '&' | '\\' | '\r' | '\n' => {
                escaped.push_str(&format!("%{:02X}", c as u32));
            }
            '<' | '>' => {
                escaped.push('\\');
                escaped.push(c);
            }
            c => escaped.push(c),
        }
    }
    format!("![](<{escaped}>)")
}

/// `unclosedBlockEnd`: what closes a fence or raw block that would swallow the embeds.
fn unclosed_block_end(text: &str) -> Option<String> {
    use markdown::mdast::Node;
    static RAW_TAG: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)^ {0,3}<(script|pre|style|textarea)(?:[\s>]|$)").ok());
    static RAW_END: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)</(?:script|pre|style|textarea)>").ok());
    static FENCE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^ {0,3}(`{3,}|~{3,})").ok());
    static CLOSING: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^ {0,3}(`{3,}|~{3,})[\t ]*$").ok());
    let tree = markdown::to_mdast(text, &markdown::ParseOptions::default()).ok()?;
    let last = tree.children()?.last()?;
    let position = last.position()?;
    let source = &text[position.start.offset..position.end.offset];
    match last {
        Node::Html(_) => {
            if let Some(tag) = RAW_TAG.as_ref()?.captures(source) {
                let closed = RAW_END.as_ref()?.is_match(source);
                return (!closed).then(|| format!("</{}>", &tag[1]));
            }
            let comment = source.trim_start_matches(' ').starts_with("<!--");
            (comment && !source.contains("-->")).then(|| "-->".to_owned())
        }
        Node::Code(_) => {
            let fence = FENCE.as_ref()?.captures(source)?[1].to_owned();
            let lines: Vec<&str> = source.lines().collect();
            let closed = lines.len() > 1
                && lines
                    .last()
                    .and_then(|line| CLOSING.as_ref()?.captures(line))
                    .is_some_and(|end| {
                        end[1].as_bytes()[0] == fence.as_bytes()[0] && end[1].len() >= fence.len()
                    });
            (!closed).then_some(fence)
        }
        _ => None,
    }
}

/// `appendGeneratedImageEmbeds`.
fn append_embeds(text: &str, paths: &[&str]) -> String {
    let mut known: Vec<String> = image_sources(text)
        .iter()
        .filter_map(|source| destination_host_path(source))
        .map(|path| comparable(&path))
        .collect();
    let mut missing = Vec::new();
    for path in paths {
        let key = comparable(path);
        if !known.contains(&key) {
            known.push(key);
            missing.push(embed(path));
        }
    }
    if missing.is_empty() {
        return text.to_owned();
    }
    let mut result = text.to_owned();
    if let Some(end) = unclosed_block_end(text) {
        if !result.ends_with(['\r', '\n']) {
            result.push('\n');
        }
        result.push_str(&end);
    }
    for embed in missing {
        if !result.is_empty() {
            result.push_str("\n\n");
        }
        result.push_str(&embed);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_images_join_the_answer_once() {
        assert_eq!(
            append_embeds("", &["/w/a b#1.png"]),
            "![](</w/a b%231.png>)"
        );
        let shown = "See ![x](</w/a.png>)";
        assert_eq!(append_embeds(shown, &["/w/a.png"]), shown);
        assert_eq!(
            append_embeds("```js\ncode", &["/w/a.png", "/w/a.png"]),
            "```js\ncode\n```\n\n![](</w/a.png>)"
        );
        assert_eq!(
            append_embeds("```js\ncode\n```", &["C:\\w\\a.png"]),
            "```js\ncode\n```\n\n![](<C:/w/a.png>)"
        );
    }
}
