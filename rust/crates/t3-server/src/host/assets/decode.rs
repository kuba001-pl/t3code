//! Payload decoding for these RPCs, as the contract schemas decode them: strings trimmed,
//! unknown keys dropped, and Effect's issue text as the defect when a payload does not fit.

use serde_json::{Map, Value, json};

use crate::rpc::Reply;
use crate::workspace::wire::die;

type Decoded<T> = Result<T, Reply>;

fn at(path: &[&str]) -> String {
    path.iter().map(|key| format!("[{key}]")).collect()
}

fn issue(message: impl std::fmt::Display, path: &[&str]) -> Reply {
    die(format!("{message}\n  at {}", at(path)))
}

/// One object level being decoded, with its path for issue text.
struct Fields<'a> {
    object: &'a Map<String, Value>,
    path: Vec<String>,
}

impl<'a> Fields<'a> {
    fn new(value: &'a Value, path: Vec<String>) -> Decoded<Self> {
        match value.as_object() {
            Some(object) => Ok(Self { object, path }),
            None => {
                let keys: Vec<&str> = path.iter().map(String::as_str).collect();
                Err(issue("Expected object", &keys))
            }
        }
    }

    fn path_with(&self, key: &str) -> Vec<String> {
        let mut path = self.path.clone();
        path.push(serde_json::to_string(key).expect("json"));
        path
    }

    fn fail(&self, key: &str, message: impl std::fmt::Display) -> Reply {
        let path = self.path_with(key);
        let keys: Vec<&str> = path.iter().map(String::as_str).collect();
        issue(message, &keys)
    }

    fn get(&self, key: &str, required: bool) -> Decoded<Option<&'a Value>> {
        match self.object.get(key) {
            None if required => Err(self.fail(key, "Missing key")),
            other => Ok(other),
        }
    }

    /// `TrimmedNonEmptyString` with an optional max length.
    fn trimmed(&self, key: &str, required: bool, max: Option<usize>) -> Decoded<Option<String>> {
        let Some(value) = self.get(key, required)? else {
            return Ok(None);
        };
        let Some(text) = value.as_str() else {
            return Err(self.fail(key, "Expected string"));
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(self.fail(key, "Expected a non-blank string"));
        }
        if let Some(max) = max
            && trimmed.encode_utf16().count() > max
        {
            return Err(self.fail(
                key,
                format!("Expected a value with a length of at most {max}"),
            ));
        }
        Ok(Some(trimmed.to_owned()))
    }

    fn literal(&self, key: &str, required: bool, allowed: &[&str]) -> Decoded<Option<String>> {
        let Some(value) = self.get(key, required)? else {
            return Ok(None);
        };
        match value.as_str().filter(|v| allowed.contains(v)) {
            Some(text) => Ok(Some(text.to_owned())),
            None => {
                let expected: Vec<String> = allowed.iter().map(|a| format!("{a:?}")).collect();
                Err(self.fail(key, format!("Expected {}", expected.join(" | "))))
            }
        }
    }

    /// An integer within bounds (`NonNegativeInt` checks).
    fn int(&self, key: &str, min: i64, max: Option<i64>) -> Decoded<i64> {
        let value = self.get(key, true)?.expect("required");
        let Some(number) = value.as_f64() else {
            return Err(self.fail(key, "Expected number"));
        };
        if number.fract() != 0.0 || !number.is_finite() {
            return Err(self.fail(key, "Expected an integer"));
        }
        if number < min as f64 {
            return Err(self.fail(
                key,
                format!("Expected a value greater than or equal to {min}"),
            ));
        }
        if let Some(max) = max
            && number > max as f64
        {
            return Err(self.fail(key, format!("Expected a value less than or equal to {max}")));
        }
        Ok(number as i64)
    }
}

fn put(out: &mut Map<String, Value>, key: &str, value: Option<String>) {
    if let Some(value) = value {
        out.insert(key.into(), json!(value));
    }
}

const RESOURCE_UNION: &str = "Expected { readonly \"_tag\": \"workspace-file\", ... } | { readonly \"_tag\": \"media-file\", readonly \"disposition\"?: \"attachment\", readonly \"hostOnly\"?: true, ... } | { readonly \"_tag\": \"draft-workspace-file\", readonly \"disposition\"?: \"attachment\", ... } | { readonly \"_tag\": \"attachment\", readonly \"renderIntent\"?: \"mcp-app\", ... } | { readonly \"_tag\": \"tool-output-image\", ... } | { readonly \"_tag\": \"project-favicon\", ... } | { readonly \"_tag\": \"native-app-icon\", ... } | { readonly \"_tag\": \"environment-theme-background\", ... } | { readonly \"_tag\": \"github-media\", ... }";

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn is_theme_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    !matches!(text, "system" | "light" | "dark")
        && (1..=48).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// `AssetCreateUrlInput.resource`, decoded.
pub fn asset_resource(payload: &Value) -> Decoded<Value> {
    let top = Fields::new(payload, Vec::new())?;
    let value = top.get("resource", true)?.expect("required");
    let fields = Fields::new(value, vec!["\"resource\"".into()])?;
    let tag = value
        .get("_tag")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut out = Map::new();
    out.insert("_tag".into(), json!(tag));
    match tag {
        "workspace-file" => {
            put(
                &mut out,
                "threadId",
                fields.trimmed("threadId", true, None)?,
            );
            put(&mut out, "path", fields.trimmed("path", true, Some(4096))?);
        }
        "media-file" => {
            put(
                &mut out,
                "threadId",
                fields.trimmed("threadId", true, None)?,
            );
            put(&mut out, "path", fields.trimmed("path", true, Some(4096))?);
            put(
                &mut out,
                "disposition",
                fields.literal("disposition", false, &["attachment"])?,
            );
            if let Some(host_only) = fields.get("hostOnly", false)? {
                if host_only != &Value::Bool(true) {
                    return Err(fields.fail("hostOnly", "Expected true"));
                }
                out.insert("hostOnly".into(), json!(true));
            }
        }
        "draft-workspace-file" => {
            put(&mut out, "cwd", fields.trimmed("cwd", true, Some(4096))?);
            put(&mut out, "path", fields.trimmed("path", true, Some(4096))?);
            put(
                &mut out,
                "disposition",
                fields.literal("disposition", false, &["attachment"])?,
            );
        }
        "attachment" => {
            put(
                &mut out,
                "attachmentId",
                fields.trimmed("attachmentId", true, Some(256))?,
            );
            put(
                &mut out,
                "fileName",
                fields.trimmed("fileName", false, Some(255))?,
            );
            put(
                &mut out,
                "mimeType",
                fields.trimmed("mimeType", false, Some(100))?,
            );
            put(
                &mut out,
                "disposition",
                fields.literal("disposition", false, &["inline", "attachment"])?,
            );
            put(
                &mut out,
                "renderIntent",
                fields.literal("renderIntent", false, &["mcp-app"])?,
            );
            if let Some(document) = fields.get("mcpAppDocumentId", false)? {
                match document.as_str().filter(|d| is_uuid(d)) {
                    Some(document) => {
                        out.insert("mcpAppDocumentId".into(), json!(document));
                    }
                    None => {
                        return Err(fields.fail("mcpAppDocumentId", "Expected a UUID"));
                    }
                }
            }
        }
        "tool-output-image" => {
            put(
                &mut out,
                "threadId",
                fields.trimmed("threadId", true, None)?,
            );
            put(&mut out, "itemId", fields.trimmed("itemId", true, None)?);
            out.insert("index".into(), json!(fields.int("index", 0, None)?));
        }
        "project-favicon" => {
            put(&mut out, "cwd", fields.trimmed("cwd", true, Some(4096))?);
            if let Some(path) = fields.get("path", false)?.filter(|v| !v.is_null()) {
                let text = path.as_str().unwrap_or_default();
                let lower = text.to_lowercase();
                let image = [
                    ".avif", ".gif", ".icns", ".ico", ".jpg", ".jpeg", ".png", ".svg", ".webp",
                ]
                .iter()
                .any(|e| lower.ends_with(e));
                if !path.is_string() || text.trim().is_empty() || text.len() > 1024 || !image {
                    return Err(fields.fail("path", "Expected a project favicon path"));
                }
                out.insert("path".into(), path.clone());
            }
        }
        "native-app-icon" => {
            let app = fields.get("app", true)?.expect("required");
            let app_fields = Fields::new(app, fields.path_with("app"))?;
            let mut decoded = Map::new();
            let app_tag = app.get("_tag").and_then(Value::as_str).unwrap_or_default();
            decoded.insert("_tag".into(), json!(app_tag));
            match app_tag {
                "app-path" => put(
                    &mut decoded,
                    "path",
                    app_fields.trimmed("path", true, Some(4096))?,
                ),
                "app-id" => put(
                    &mut decoded,
                    "appId",
                    app_fields.trimmed("appId", true, Some(512))?,
                ),
                "display-name" => put(
                    &mut decoded,
                    "displayName",
                    app_fields.trimmed("displayName", true, Some(160))?,
                ),
                _ => {
                    return Err(fields.fail("app", "Expected a native app reference"));
                }
            }
            out.insert("app".into(), Value::Object(decoded));
        }
        "environment-theme-background" => {
            let theme = fields.get("themeId", true)?.expect("required");
            match theme.as_str().filter(|t| is_theme_id(t)) {
                Some(theme) => {
                    out.insert("themeId".into(), json!(theme));
                }
                None => {
                    return Err(fields.fail("themeId", "Expected a theme id"));
                }
            }
        }
        "github-media" => {
            put(&mut out, "cwd", fields.trimmed("cwd", true, Some(4096))?);
            put(&mut out, "url", fields.trimmed("url", true, Some(2048))?);
            put(
                &mut out,
                "repository",
                fields.trimmed("repository", false, Some(512))?,
            );
        }
        _ => return Err(issue(RESOURCE_UNION, &["\"resource\""])),
    }
    Ok(Value::Object(out))
}

/// `AttachmentCreateUploadUrlInput`: an image (supported raster types, 10 MiB) or a file.
pub fn upload_input(payload: &Value) -> Decoded<Value> {
    let fields = Fields::new(payload, Vec::new())?;
    let file = payload.get("type").and_then(Value::as_str) == Some("file");
    let mut out = Map::new();
    if file {
        out.insert("type".into(), json!("file"));
        put(&mut out, "name", fields.trimmed("name", true, Some(255))?);
        put(
            &mut out,
            "mimeType",
            fields.trimmed("mimeType", true, Some(100))?,
        );
        out.insert(
            "sizeBytes".into(),
            json!(fields.int(
                "sizeBytes",
                1,
                Some(super::upload::MAX_DIRECT_FILE_BYTES as i64)
            )?),
        );
    } else {
        put(&mut out, "type", fields.literal("type", false, &["image"])?);
        put(&mut out, "name", fields.trimmed("name", true, Some(255))?);
        put(
            &mut out,
            "mimeType",
            fields.literal(
                "mimeType",
                true,
                &["image/gif", "image/jpeg", "image/png", "image/webp"],
            )?,
        );
        out.insert(
            "sizeBytes".into(),
            json!(fields.int("sizeBytes", 1, Some(10 * 1024 * 1024))?),
        );
    }
    Ok(Value::Object(out))
}

/// `AttachmentDeleteInput.attachmentId`.
pub fn attachment_delete(payload: &Value) -> Decoded<String> {
    Ok(Fields::new(payload, Vec::new())?
        .trimmed("attachmentId", true, Some(256))?
        .expect("required"))
}

/// One `UploadChatImageAttachment`.
pub struct UploadImage {
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub data_url: String,
}

/// `PersistChatAttachmentsInput`.
pub struct PersistInput {
    pub thread_id: String,
    pub message_id: String,
    pub attachments: Vec<UploadImage>,
}

pub fn persist_input(payload: &Value) -> Decoded<PersistInput> {
    let fields = Fields::new(payload, Vec::new())?;
    let thread_id = fields.trimmed("threadId", true, None)?.expect("required");
    let message_id = fields.trimmed("messageId", true, None)?.expect("required");
    let list = fields.get("attachments", true)?.expect("required");
    let Some(items) = list.as_array() else {
        return Err(fields.fail("attachments", "Expected array"));
    };
    let mut attachments = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let mut path = fields.path_with("attachments");
        path.push(index.to_string());
        let item_fields = Fields::new(item, path)?;
        item_fields.literal("type", true, &["image"])?;
        let name = item_fields
            .trimmed("name", true, Some(255))?
            .expect("required");
        let mime_type = item_fields
            .trimmed("mimeType", true, Some(100))?
            .expect("required");
        if !mime_type.to_lowercase().starts_with("image/") {
            return Err(item_fields.fail(
                "mimeType",
                "Expected a string matching the RegExp ^image\\/",
            ));
        }
        let size_bytes = item_fields.int("sizeBytes", 0, Some(10 * 1024 * 1024))? as u64;
        let data_url = item_fields
            .trimmed("dataUrl", true, Some(14_000_000))?
            .expect("required");
        attachments.push(UploadImage {
            name,
            mime_type,
            size_bytes,
            data_url,
        });
    }
    Ok(PersistInput {
        thread_id,
        message_id,
        attachments,
    })
}
