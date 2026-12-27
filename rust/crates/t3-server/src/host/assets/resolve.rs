//! `resolveAsset` (`AssetAccess.ts`): a signed, unexpired token back to the one file (or bytes)
//! it grants, re-checking confinement at request time because links can be repointed.

use serde_json::Value;

use super::files::{
    OpenMedia, is_preview_dependency_path, observe_preview_file, open_media_file,
    resolve_canonical_file, resolve_canonical_workspace_file,
};
use super::issue::project_favicon_bytes;
use super::mime::{
    host_preview_mime_type_from_extension, is_project_favicon_path, is_workspace_preview_entry_path,
};
use super::{signer, store, tool_images};
use crate::SharedState;
use crate::workspace::paths;

pub enum Resolved {
    File {
        path: String,
        download: bool,
        file_name: Option<String>,
        mime_type: Option<String>,
        media: Option<Box<OpenMedia>>,
        file_preview: bool,
    },
    Bytes {
        bytes: Vec<u8>,
        mime_type: String,
    },
    /// Media a pull request's text points at, still to be fetched from its host.
    HostMedia {
        url: String,
        cwd: String,
        repository: Option<String>,
        expires_at: f64,
    },
}

impl Resolved {
    fn file(path: String) -> Self {
        Self::File {
            path,
            download: false,
            file_name: None,
            mime_type: None,
            media: None,
            file_preview: false,
        }
    }
}

/// The claims when the payload is a signed claims object this server understands.
pub fn verified_claims(key: &[u8], token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let (payload, signature) = (parts.next()?, parts.next()?);
    if payload.is_empty() || signature.is_empty() || !signer::verify(key, payload, signature) {
        return None;
    }
    let claims: Value = serde_json::from_str(&signer::decode_payload(payload)?).ok()?;
    (claims.get("version")? == 1).then_some(())?;
    claims.get("expiresAt")?.as_f64()?;
    Some(claims)
}

fn text<'a>(claims: &'a Value, key: &str) -> Option<&'a str> {
    claims.get(key).and_then(Value::as_str)
}

/// `decodeURIComponent`, failing on malformed escapes.
pub fn decode_uri_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let digits = value
                .get(index + 1..index + 3)
                .filter(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()))?;
            out.push(u8::from_str_radix(digits, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn favicon_asset(path: String) -> Option<Resolved> {
    if !is_project_favicon_path(&path) {
        return None;
    }
    if !path.to_lowercase().ends_with(".icns") {
        return Some(Resolved::file(path));
    }
    Some(Resolved::Bytes {
        bytes: project_favicon_bytes(&path)?,
        mime_type: "image/png".into(),
    })
}

/// Runs on a blocking thread. `tool_image` is the item lookup for `tool-output-image` claims.
pub fn resolve(
    state: &SharedState,
    claims: &Value,
    relative_path: &str,
    now: i64,
    tool_image: Option<(String, Vec<u8>)>,
) -> Option<Resolved> {
    if claims.get("expiresAt")?.as_f64()? <= now as f64 {
        return None;
    }
    match text(claims, "kind")? {
        "attachment" => {
            let path = store::resolve_by_id(
                &state.config.attachments_dir(),
                text(claims, "attachmentId")?,
            )?;
            if !std::fs::metadata(&path).ok()?.is_file() {
                return None;
            }
            return Some(Resolved::File {
                path: path.to_string_lossy().into_owned(),
                download: claims.get("download") == Some(&Value::Bool(true)),
                file_name: text(claims, "fileName").map(str::to_owned),
                mime_type: text(claims, "mimeType").map(str::to_owned),
                media: None,
                file_preview: false,
            });
        }
        "project-favicon" => {
            let relative = text(claims, "relativePath")?;
            let path = resolve_canonical_workspace_file(
                state,
                text(claims, "workspaceRoot")?,
                relative,
                None,
                false,
            )
            .ok()??;
            return favicon_asset(path);
        }
        "project-favicon-external" => {
            let file_path = text(claims, "filePath")?;
            let path = resolve_canonical_file(state, file_path).ok()??;
            return (path == file_path).then(|| favicon_asset(path)).flatten();
        }
        "tool-output-image" => {
            let (mime_type, bytes) = tool_image?;
            return Some(Resolved::Bytes { bytes, mime_type });
        }
        "environment-theme-background" => {
            let themes = std::fs::canonicalize(state.config.state_dir.join("themes")).ok()?;
            let theme = text(claims, "themeId")?;
            for extension in ["webp", "png", "jpg", "jpeg"] {
                let path = themes.join(format!("{theme}.{extension}"));
                let Ok(info) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if !info.is_file() || info.len() > 16 * 1024 * 1024 {
                    continue;
                }
                let path = path.to_string_lossy().into_owned();
                let media = open_media_file(&path, None).ok()??;
                return Some(Resolved::File {
                    path,
                    download: false,
                    file_name: None,
                    mime_type: None,
                    media: Some(Box::new(media)),
                    file_preview: false,
                });
            }
            return None;
        }
        "github-media" => {
            return Some(Resolved::HostMedia {
                url: text(claims, "url")?.to_owned(),
                cwd: text(claims, "cwd")?.to_owned(),
                repository: text(claims, "repository").map(str::to_owned),
                expires_at: claims.get("expiresAt")?.as_f64()?,
            });
        }
        // Native app icons resolve only on macOS.
        "native-app-icon" => return None,
        _ => {}
    }
    let decoded = decode_uri_component(relative_path)?;
    match text(claims, "kind")? {
        "media-file-exact" => {
            let file_path = text(claims, "filePath")?;
            if decoded != paths::basename(file_path) {
                return None;
            }
            if resolve_canonical_file(state, file_path).ok()?.as_deref() != Some(file_path) {
                return None;
            }
            let download = claims.get("download") == Some(&Value::Bool(true));
            let mime_type = if download {
                "application/octet-stream"
            } else {
                host_preview_mime_type_from_extension(&paths::extname(file_path))?
            };
            let media = open_media_file(
                file_path,
                Some((text(claims, "device")?, text(claims, "inode")?)),
            )
            .ok()??;
            Some(Resolved::File {
                path: file_path.to_owned(),
                download,
                file_name: download.then(|| paths::basename(file_path)),
                mime_type: Some(mime_type.to_owned()),
                media: Some(Box::new(media)),
                file_preview: false,
            })
        }
        "workspace-file-exact" => {
            let relative = text(claims, "relativePath")?;
            if decoded != paths::basename(relative) {
                return None;
            }
            let path = resolve_canonical_workspace_file(
                state,
                text(claims, "workspaceRoot")?,
                relative,
                None,
                false,
            )
            .ok()??;
            // Checked again here: a link can be repointed after its URL was issued.
            is_workspace_preview_entry_path(&path).then(|| Resolved::file(path))
        }
        "workspace-file" => {
            if !is_preview_dependency_path(&decoded) {
                return None;
            }
            let root = text(claims, "workspaceRoot")?;
            let base = text(claims, "baseRelativePath")?;
            let joined = if base == "." {
                decoded.clone()
            } else {
                paths::join(&[base, &decoded])
            };
            let entry = text(claims, "entryFileName");
            if let Some(entry) = entry {
                // Before the file is read, so the recorded state is never newer than the response.
                observe_preview_file(root, &paths::join(&[base, entry]), &joined);
            }
            let path = resolve_canonical_workspace_file(
                state,
                root,
                &joined,
                Some(base),
                entry == Some(decoded.as_str()),
            )
            .ok()??;
            Some(Resolved::File {
                path,
                download: false,
                file_name: None,
                mime_type: None,
                media: None,
                file_preview: true,
            })
        }
        _ => None,
    }
}

/// The tool output image a `tool-output-image` claims object names, if the claims are one.
pub async fn tool_image_for(state: &SharedState, claims: &Value) -> Option<(String, Vec<u8>)> {
    if text(claims, "kind")? != "tool-output-image" {
        return None;
    }
    tool_images::read(
        state,
        text(claims, "threadId")?,
        text(claims, "itemId")?,
        claims.get("index")?.as_u64()?,
    )
    .await
    .ok()
    .flatten()
}
