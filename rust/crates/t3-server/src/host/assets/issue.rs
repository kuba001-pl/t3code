//! `issueAssetUrl` (`apps/server/src/assets/AssetAccess.ts`): checks a resource and signs claims
//! naming exactly what the URL may serve. Runs on a blocking thread (filesystem only).

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::files::{
    canonical_path, image_dimensions_at, media_file_revision, open_media_file, preview_revision,
    read_header, resolve_canonical_file, resolve_canonical_workspace_file,
};
use super::mime::{
    IMAGE_DIMENSIONS_HEADER_BYTES, host_preview_mime_type_from_extension, is_project_favicon_path,
    is_workspace_audio_preview_path, is_workspace_preview_entry_path,
    is_workspace_video_preview_path, read_image_dimensions,
};
use super::{ASSET_ROUTE_PREFIX, favicon, signer, store};
use crate::SharedState;
use crate::forge::github::media;
use crate::workspace::paths;
use crate::workspace::wire::{io_defect, tagged_defect};

const TOKEN_TTL_MS: i64 = 60 * 60 * 1000;
const PROJECT_FAVICON_BUCKET_MS: i64 = 30 * 60 * 1000;
const HTML_ATTACHMENT_BUCKET_MS: i64 = 30 * 60 * 1000;
const HEADER_IMAGE_EXTENSIONS: &[&str] = &[".png", ".jpg", ".jpeg", ".gif", ".webp"];

/// An `AssetAccessError` as its wire value.
pub fn asset_error(tag: &str, resource: &Value, extra: &[(&str, Value)]) -> Value {
    let mut error = Map::new();
    error.insert("_tag".into(), json!(tag));
    error.insert("resource".into(), resource.clone());
    for (key, value) in extra {
        error.insert((*key).into(), value.clone());
    }
    Value::Object(error)
}

/// What the caller resolved before the blocking part runs.
pub struct IssueInput {
    pub resource: Value,
    /// A home-expanded, host-drive-mapped path for `media-file` / `draft-workspace-file`.
    pub host_path: Option<String>,
    pub workspace_root: Option<String>,
    pub project_favicon_path: Option<String>,
    /// The tool output image's `(mimeType, bytes)`, already looked up.
    pub tool_image: Option<(String, Vec<u8>)>,
}

struct Finalized {
    claims: Value,
    file_name: String,
    file_revision: Option<String>,
    image_dimensions: Option<(u32, u32)>,
}

fn str_of<'a>(resource: &'a Value, key: &str) -> Option<&'a str> {
    resource.get(key).and_then(Value::as_str)
}

fn header_image(path: &str) -> bool {
    HEADER_IMAGE_EXTENSIONS.contains(&paths::extname(path).to_lowercase().as_str())
}

/// `finalizeAbsoluteMediaFileAsset`: a single-file grant pinned to the file's device and inode.
fn finalize_absolute(
    state: &SharedState,
    resource: &Value,
    requested: &str,
    expected_canonical: Option<&str>,
    workspace_root: Option<&str>,
    expires_at: i64,
) -> Result<Finalized, Value> {
    let tag = str_of(resource, "_tag").unwrap_or_default();
    let not_found = || {
        asset_error(
            "AssetWorkspaceAssetNotFoundError",
            resource,
            &[("checkedPath", json!(requested))],
        )
    };
    let inspection = |error: std::io::Error, path: &str| {
        asset_error(
            "AssetWorkspaceAssetInspectionError",
            resource,
            &[("cause", io_defect(&error, "realpath", path))],
        )
    };
    let resolved = paths::resolve(&[requested]);
    // Resolving a network path would sign in to its host, so only the thread's project may be one.
    if paths::is_network_path(requested)
        && workspace_root
            .is_none_or(|root| !paths::is_within_root(&resolved, &paths::resolve(&[root])))
    {
        return Err(not_found());
    }
    let canonical =
        resolve_canonical_file(state, &resolved).map_err(|e| inspection(e, &resolved))?;
    let Some(canonical) = canonical.filter(|c| expected_canonical.is_none_or(|e| e == c)) else {
        return Err(not_found());
    };
    let download = matches!(tag, "media-file" | "draft-workspace-file")
        && str_of(resource, "disposition") == Some("attachment");
    if !download && host_preview_mime_type_from_extension(&paths::extname(&canonical)).is_none() {
        return Err(asset_error(
            "AssetPreviewTypeValidationError",
            resource,
            &[],
        ));
    }
    let opened = open_media_file(&canonical, None).map_err(|error| {
        let open = tagged_defect(
            "MediaFileOpenError",
            format!("Failed to open media file '{canonical}'."),
            Some(io_defect(&error, "open", &canonical)),
        );
        asset_error(
            "AssetWorkspaceAssetInspectionError",
            resource,
            &[("cause", open)],
        )
    })?;
    let Some(opened) = opened else {
        return Err(not_found());
    };
    let dimensions = if header_image(&canonical) {
        read_header(&opened.file, IMAGE_DIMENSIONS_HEADER_BYTES)
            .ok()
            .and_then(|header| read_image_dimensions(&header))
    } else {
        None
    };
    use std::os::unix::fs::MetadataExt;
    let mut claims = Map::new();
    claims.insert("version".into(), json!(1));
    claims.insert("kind".into(), json!("media-file-exact"));
    claims.insert("filePath".into(), json!(canonical));
    if download {
        claims.insert("download".into(), json!(true));
    }
    claims.insert("device".into(), json!(opened.info.dev().to_string()));
    claims.insert("inode".into(), json!(opened.info.ino().to_string()));
    claims.insert("expiresAt".into(), json!(expires_at));
    Ok(Finalized {
        claims: Value::Object(claims),
        file_name: paths::basename(&canonical),
        file_revision: Some(media_file_revision(&opened.info)),
        image_dimensions: dimensions,
    })
}

/// `finalizeWorkspaceFileAsset`.
fn finalize_workspace(
    state: &SharedState,
    resource: &Value,
    workspace_root: &str,
    requested: &str,
    expires_at: i64,
) -> Result<Finalized, Value> {
    let inspection = |error: std::io::Error| {
        asset_error(
            "AssetWorkspaceAssetInspectionError",
            resource,
            &[("cause", io_defect(&error, "realpath", workspace_root))],
        )
    };
    let relative_request = if paths::is_absolute(requested) {
        paths::relative(workspace_root, requested)
    } else {
        requested.to_owned()
    };
    let (absolute, relative) = paths::resolve_within_root(workspace_root, &relative_request)
        .map_err(|outside| {
            asset_error(
                "AssetWorkspacePathValidationError",
                resource,
                &[("cause", outside.defect())],
            )
        })?;
    let draft_media = str_of(resource, "_tag") == Some("draft-workspace-file")
        && (str_of(resource, "disposition") == Some("attachment")
            || is_workspace_audio_preview_path(&relative)
            || is_workspace_video_preview_path(&relative));
    if !draft_media && !is_workspace_preview_entry_path(&relative) {
        return Err(asset_error(
            "AssetPreviewTypeValidationError",
            resource,
            &[],
        ));
    }
    let canonical = resolve_canonical_workspace_file(state, workspace_root, &relative, None, false)
        .map_err(inspection)?;
    let Some(canonical) = canonical else {
        // A link out of the root gets the single-file grant an absolute path would.
        if let Some(linked) = resolve_canonical_file(state, &absolute).map_err(inspection)? {
            return finalize_absolute(
                state,
                resource,
                &linked,
                Some(&linked),
                Some(workspace_root),
                expires_at,
            );
        }
        return Err(asset_error(
            "AssetWorkspaceAssetNotFoundError",
            resource,
            &[],
        ));
    };
    if draft_media {
        return finalize_absolute(
            state,
            resource,
            &canonical,
            Some(&canonical),
            Some(workspace_root),
            expires_at,
        );
    }
    // The response type follows the file a link points at, so that file must be previewable too.
    if !is_workspace_preview_entry_path(&canonical) {
        return Err(asset_error(
            "AssetPreviewTypeValidationError",
            resource,
            &[],
        ));
    }
    let canonical_root = canonical_path(workspace_root).map_err(|error| {
        asset_error(
            "AssetWorkspaceResolutionError",
            resource,
            &[("cause", io_defect(&error, "realpath", workspace_root))],
        )
    })?;
    let image_dimensions = if header_image(&relative) {
        image_dimensions_at(&canonical)
    } else {
        None
    };
    let file_name = paths::basename(&relative);
    let lower = relative.to_lowercase();
    if !(lower.ends_with(".html") || lower.ends_with(".htm")) {
        return Ok(Finalized {
            claims: json!({
                "version": 1,
                "kind": "workspace-file-exact",
                "workspaceRoot": canonical_root,
                "relativePath": relative,
                "expiresAt": expires_at,
            }),
            file_name,
            file_revision: None,
            image_dimensions,
        });
    }
    Ok(Finalized {
        claims: json!({
            "version": 1,
            "kind": "workspace-file",
            "workspaceRoot": canonical_root,
            "baseRelativePath": paths::dirname(&relative),
            "entryFileName": file_name,
            "expiresAt": expires_at,
        }),
        file_revision: preview_revision(&canonical_root, &relative),
        file_name,
        image_dimensions,
    })
}

fn normalize_root(resource: &Value, root: &str) -> Result<String, Value> {
    paths::normalize_workspace_root(root, false).map_err(|error| {
        asset_error(
            "AssetWorkspaceRootNormalizationError",
            resource,
            &[("cause", error.defect())],
        )
    })
}

/// `extractIcnsPng`: the smallest embedded PNG at least `min_size` wide, else the largest.
fn extract_icns_png(bytes: &[u8], min_size: u32) -> Option<Vec<u8>> {
    let be =
        |at: usize| u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    if bytes.len() < 8 || be(0) != 0x6963_6e73 {
        return None;
    }
    let end = (be(4) as usize).min(bytes.len());
    let mut best: Option<(&[u8], u32)> = None;
    let mut offset = 8;
    while offset + 8 <= end {
        let length = be(offset + 4) as usize;
        if length < 8 || offset + length > end {
            break;
        }
        let entry = &bytes[offset + 8..offset + length];
        let is_png = entry.len() >= 4 && be(offset + 8) == 0x8950_4e47;
        offset += length;
        let Some(width) = is_png
            .then(|| read_image_dimensions(entry))
            .flatten()
            .map(|(w, _)| w)
        else {
            continue;
        };
        let better = match best {
            None => true,
            Some((_, current)) if current < min_size => width > current,
            Some((_, current)) => width >= min_size && width < current,
        };
        if better {
            best = Some((entry, width));
        }
    }
    best.map(|(png, _)| png.to_vec())
}

/// Browsers cannot draw `.icns`; the favicon route serves its embedded PNG.
pub fn project_favicon_bytes(path: &str) -> Option<Vec<u8>> {
    extract_icns_png(&std::fs::read(path).ok()?, 96)
}

/// `issueAssetUrl`: the `AssetCreateUrlResult`, or the `AssetAccessError`.
pub fn issue(state: &SharedState, input: IssueInput, now: i64) -> Result<Value, Value> {
    let resource = &input.resource;
    let tag = str_of(resource, "_tag").unwrap_or_default();
    let mut expires_at = now + TOKEN_TTL_MS;
    let mut source_path = None;
    let finalized = match tag {
        "media-file" => {
            let mut requested = input.host_path.clone().unwrap_or_default();
            if !paths::is_absolute(&requested) {
                let Some(root) = input.workspace_root.as_deref() else {
                    return Err(asset_error(
                        "AssetWorkspaceContextNotFoundError",
                        resource,
                        &[],
                    ));
                };
                let root = normalize_root(resource, root)?;
                requested = paths::resolve(&[&root, &requested]);
            }
            finalize_absolute(
                state,
                resource,
                &requested,
                None,
                input.workspace_root.as_deref(),
                expires_at,
            )?
        }
        "workspace-file" => {
            let Some(root) = input.workspace_root.as_deref() else {
                return Err(asset_error(
                    "AssetWorkspaceContextNotFoundError",
                    resource,
                    &[],
                ));
            };
            let root = normalize_root(resource, root)?;
            finalize_workspace(
                state,
                resource,
                &root,
                str_of(resource, "path").unwrap_or_default(),
                expires_at,
            )?
        }
        "draft-workspace-file" => {
            let draft_root = input
                .workspace_root
                .clone()
                .unwrap_or_else(|| str_of(resource, "cwd").unwrap_or_default().to_owned());
            let host_path = input.host_path.clone().unwrap_or_default();
            if paths::is_absolute(&host_path) {
                finalize_absolute(
                    state,
                    resource,
                    &host_path,
                    None,
                    Some(&draft_root),
                    expires_at,
                )?
            } else {
                let root = normalize_root(resource, &draft_root)?;
                finalize_workspace(
                    state,
                    resource,
                    &root,
                    str_of(resource, "path").unwrap_or_default(),
                    expires_at,
                )?
            }
        }
        "attachment" => issue_attachment(state, resource, expires_at)?,
        "project-favicon" => {
            let (finalized, source) =
                issue_project_favicon(state, resource, input.project_favicon_path.as_deref(), now)?;
            source_path = source;
            expires_at =
                (now.div_euclid(PROJECT_FAVICON_BUCKET_MS) + 2) * PROJECT_FAVICON_BUCKET_MS;
            finalized
        }
        "tool-output-image" => {
            let Some((mime_type, bytes)) = input.tool_image.as_ref() else {
                return Err(asset_error(
                    "AssetWorkspaceAssetNotFoundError",
                    resource,
                    &[],
                ));
            };
            let index = resource.get("index").and_then(Value::as_u64).unwrap_or(0);
            Finalized {
                claims: json!({
                    "version": 1,
                    "kind": "tool-output-image",
                    "threadId": resource["threadId"],
                    "itemId": resource["itemId"],
                    "index": index,
                    "expiresAt": expires_at,
                }),
                file_name: format!("image-{}.{}", index + 1, &mime_type["image/".len()..]),
                file_revision: None,
                image_dimensions: read_image_dimensions(bytes),
            }
        }
        "environment-theme-background" => {
            let theme = str_of(resource, "themeId").unwrap_or_default();
            Finalized {
                claims: json!({
                    "version": 1,
                    "kind": "environment-theme-background",
                    "themeId": theme,
                    "expiresAt": expires_at,
                }),
                file_name: format!("{theme}-background"),
                file_revision: None,
                image_dimensions: None,
            }
        }
        "native-app-icon" => Finalized {
            claims: json!({
                "version": 1,
                "kind": "native-app-icon",
                "app": resource["app"],
                "expiresAt": expires_at,
            }),
            file_name: "native-app-icon.png".into(),
            file_revision: None,
            image_dimensions: None,
        },
        _ => {
            let Some(media) = str_of(resource, "url").and_then(media::media_url) else {
                return Err(json!({"_tag": "AssetGitHubMediaUrlValidationError"}));
            };
            let mut claims = json!({
                "version": 1,
                "kind": "github-media",
                "cwd": resource["cwd"],
                "url": media.fetch_url,
            });
            if let Some(repository) = str_of(resource, "repository") {
                claims["repository"] = json!(repository);
            }
            claims["expiresAt"] = json!(expires_at);
            Finalized {
                claims,
                file_name: media.file_name,
                file_revision: None,
                image_dimensions: None,
            }
        }
    };
    let mut claims = finalized.claims;
    if tag == "project-favicon" {
        claims["expiresAt"] = json!(expires_at);
    }
    if claims["kind"] == "attachment" && claims.get("mimeType") == Some(&json!("text/html")) {
        // Stable URLs let immutable HTML reloads hit the cache; image retries need fresh URLs.
        expires_at = (expires_at + HTML_ATTACHMENT_BUCKET_MS - 1)
            .div_euclid(HTML_ATTACHMENT_BUCKET_MS)
            * HTML_ATTACHMENT_BUCKET_MS;
        claims["expiresAt"] = json!(expires_at);
    }
    let key = signer::load_key(&state.config.secrets_dir()).map_err(|error| {
        asset_error(
            "AssetSigningKeyLoadError",
            resource,
            &[(
                "cause",
                io_defect(
                    &error,
                    "open",
                    &state.config.secrets_dir().to_string_lossy(),
                ),
            )],
        )
    })?;
    let encoded = signer::encode_payload(&serde_json::to_string(&claims).expect("json"));
    let signature = signer::sign(&key, &encoded);
    let mut result = Map::new();
    result.insert(
        "relativeUrl".into(),
        json!(format!(
            "{ASSET_ROUTE_PREFIX}/{encoded}.{signature}/{}",
            crate::auth::encode_uri_component(&finalized.file_name)
        )),
    );
    result.insert("expiresAt".into(), json!(expires_at));
    if let Some(source) = source_path {
        result.insert("sourcePath".into(), json!(source));
    }
    if let Some((width, height)) = finalized.image_dimensions {
        result.insert(
            "imageDimensions".into(),
            json!({"width": width, "height": height}),
        );
    }
    if let Some(revision) = finalized.file_revision {
        result.insert("fileRevision".into(), json!(revision));
    }
    if claims.get("mcpAppDocumentId").is_some() {
        result.insert(
            "mcpAppDocumentProof".into(),
            json!(signer::sign(&key, &format!("mcp-app-document:{encoded}"))),
        );
    }
    Ok(Value::Object(result))
}

/// Server-assigned extensions decide inline types, never client MIME types.
fn inline_preview_mime_type(extension: &str) -> Option<&'static str> {
    match extension {
        "svg" => Some("image/svg+xml"),
        "pdf" => Some("application/pdf"),
        "html" | "htm" => Some("text/html"),
        _ => host_preview_mime_type_from_extension(&format!(".{extension}")),
    }
}

/// `INLINE_VIDEO_MIME_TYPE_PATTERN`.
pub fn is_inline_video_mime(value: &str) -> bool {
    value.len() > 6
        && value[..6].eq_ignore_ascii_case("video/")
        && value[6..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_!#$&^.+-".contains(&b))
}

fn issue_attachment(
    state: &SharedState,
    resource: &Value,
    expires_at: i64,
) -> Result<Finalized, Value> {
    let id = str_of(resource, "attachmentId").unwrap_or_default();
    let Some(path) = store::resolve_by_id(&state.config.attachments_dir(), id) else {
        return Err(asset_error("AssetAttachmentNotFoundError", resource, &[]));
    };
    let path = path.to_string_lossy().into_owned();
    let extension = store::file_extension(id);
    let claimed = str_of(resource, "mimeType");
    let video_mime = claimed
        .and_then(|m| m.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_owned();
    let is_video = is_inline_video_mime(&video_mime);
    let inline = match (&extension, str_of(resource, "disposition")) {
        (Some(extension), Some("inline")) => inline_preview_mime_type(extension),
        _ => None,
    };
    let image_dimensions = if extension.is_none() {
        canonical_path(&path)
            .ok()
            .and_then(|real| image_dimensions_at(&real))
    } else {
        None
    };
    let download = extension.is_some() && !is_video && inline.is_none();
    let mime_type = inline
        .map(str::to_owned)
        .or_else(|| is_video.then(|| video_mime.clone()))
        .or_else(|| {
            if download {
                claimed.map(str::to_owned)
            } else {
                None
            }
        });
    let mut claims = Map::new();
    claims.insert("version".into(), json!(1));
    claims.insert("kind".into(), json!("attachment"));
    claims.insert("attachmentId".into(), json!(id));
    if download {
        claims.insert("download".into(), json!(true));
    }
    if let Some(name) = str_of(resource, "fileName") {
        claims.insert("fileName".into(), json!(name));
    }
    if let Some(mime) = &mime_type {
        claims.insert("mimeType".into(), json!(mime));
    }
    if str_of(resource, "renderIntent") == Some("mcp-app") && inline == Some("text/html") {
        claims.insert("renderIntent".into(), json!("mcp-app"));
        if let Some(document) = str_of(resource, "mcpAppDocumentId") {
            claims.insert("mcpAppDocumentId".into(), json!(document));
        }
    }
    claims.insert("expiresAt".into(), json!(expires_at));
    Ok(Finalized {
        claims: Value::Object(claims),
        file_name: str_of(resource, "fileName")
            .map(str::to_owned)
            .unwrap_or_else(|| paths::basename(&path)),
        file_revision: None,
        image_dimensions,
    })
}

fn issue_project_favicon(
    state: &SharedState,
    resource: &Value,
    override_path: Option<&str>,
    now: i64,
) -> Result<(Finalized, Option<String>), Value> {
    let inspection = |error: std::io::Error, path: &str| {
        asset_error(
            "AssetProjectFaviconInspectionError",
            resource,
            &[("cause", io_defect(&error, "realpath", path))],
        )
    };
    let root = normalize_root(resource, str_of(resource, "cwd").unwrap_or_default())?;
    let favicon = favicon::resolve_path(&root, override_path).map_err(|error| {
        asset_error(
            "AssetProjectFaviconResolutionError",
            resource,
            &[("cause", error.defect())],
        )
    })?;
    let external = match (&favicon, override_path) {
        (Some(found), Some(path)) => {
            paths::is_absolute(path) && paths::normalize(found) == paths::normalize(path)
        }
        _ => false,
    };
    let relative = favicon
        .as_deref()
        .filter(|_| !external)
        .map(|found| paths::relative(&root, found));
    let source = if external {
        favicon.clone()
    } else {
        relative.clone()
    };
    if let Some(source) = &source
        && !is_project_favicon_path(source)
    {
        return Err(asset_error(
            "AssetPreviewTypeValidationError",
            resource,
            &[],
        ));
    }
    let canonical = match &source {
        Some(source) if external => {
            resolve_canonical_file(state, source).map_err(|e| inspection(e, source))?
        }
        Some(source) => resolve_canonical_workspace_file(state, &root, source, None, false)
            .map_err(|e| inspection(e, source))?,
        None => None,
    };
    if source.is_some() && canonical.is_none() {
        return Err(asset_error(
            "AssetProjectFaviconNotFoundError",
            resource,
            &[],
        ));
    }
    if let Some(canonical) = &canonical
        && !is_project_favicon_path(canonical)
    {
        return Err(asset_error(
            "AssetPreviewTypeValidationError",
            resource,
            &[],
        ));
    }
    let claims = match (&canonical, external) {
        (Some(canonical), true) => json!({
            "version": 1,
            "kind": "project-favicon-external",
            "filePath": canonical,
            "expiresAt": now,
        }),
        _ => json!({
            "version": 1,
            "kind": "project-favicon",
            "workspaceRoot": canonical_path(&root).map_err(|error| asset_error(
                "AssetWorkspaceResolutionError",
                resource,
                &[("cause", io_defect(&error, "realpath", &root))],
            ))?,
            "relativePath": relative,
            "expiresAt": now,
        }),
    };
    let file_name = match (&source, &canonical) {
        (Some(source), Some(canonical)) => {
            let bytes = std::fs::read(canonical).map_err(|e| inspection(e, canonical))?;
            format!(
                "v{}-{}",
                store::hex(&Sha256::digest(&bytes)),
                paths::basename(source)
            )
        }
        _ => "project-favicon-missing".into(),
    };
    Ok((
        Finalized {
            claims,
            file_name,
            file_revision: None,
            image_dimensions: None,
        },
        source,
    ))
}
