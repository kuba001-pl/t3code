//! Assets and attachments: `assets.createUrl`, `assets.persistChatAttachments`,
//! `attachments.createUploadUrl`, `attachments.delete` (`apps/server/src/ws.ts`), and the
//! signed-URL routes that serve assets and accept uploads (`apps/server/src/http.ts`).
//! Scopes follow `RpcAuthorization.ts`.

pub(crate) mod claim;
mod decode;
pub mod favicon;
pub(crate) mod files;
mod host_media;
mod issue;
pub(crate) mod mime;
mod mime_db;
mod persist;
mod resolve;
pub(crate) mod serve;
pub(crate) mod signer;
pub(crate) mod store;
pub(crate) mod tool_images;
pub mod upload;

pub(crate) use resolve::decode_uri_component;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::paths;
use crate::workspace::wire::{fail, require, success, tagged_defect};

pub const ASSET_ROUTE_PREFIX: &str = "/api/assets";

const READ: &str = "orchestration:read";
const OPERATE: &str = "orchestration:operate";
const FILESYSTEM_READ: &str = "filesystem:read";

/// Handles `assets.*` / `attachments.*` RPCs.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    Some(match tag {
        "assets.createUrl" => {
            let resource = match decode::asset_resource(payload) {
                Ok(resource) => resource,
                Err(reply) => return Some(reply),
            };
            let filesystem = match resource["_tag"].as_str().unwrap_or_default() {
                "workspace-file" | "media-file" | "draft-workspace-file" => true,
                "native-app-icon" => resource["app"]["_tag"] == "app-path",
                _ => false,
            };
            if let Some(denied) =
                require(session, &[if filesystem { FILESYSTEM_READ } else { READ }])
            {
                return Some(denied);
            }
            match create_url(state, resource).await {
                Ok(value) => success(value),
                Err(error) => fail(error),
            }
        }
        "assets.persistChatAttachments" => {
            if let Some(denied) = require(session, &[OPERATE]) {
                return Some(denied);
            }
            let input = match decode::persist_input(payload) {
                Ok(input) => input,
                Err(reply) => return Some(reply),
            };
            let state = state.clone();
            match tokio::task::spawn_blocking(move || persist::persist(&state, &input)).await {
                Ok(Ok(attachments)) => success(json!({"attachments": attachments})),
                Ok(Err(error)) => fail(error),
                Err(_) => crate::workspace::wire::die("persistChatAttachments panicked"),
            }
        }
        "attachments.createUploadUrl" => {
            if let Some(denied) = require(session, &[OPERATE]) {
                return Some(denied);
            }
            let input = match decode::upload_input(payload) {
                Ok(input) => input,
                Err(reply) => return Some(reply),
            };
            let state = state.clone();
            let now = crate::time::now_ms();
            match tokio::task::spawn_blocking(move || upload::issue(&state, &input, now)).await {
                Ok(Ok(value)) => success(value),
                Ok(Err(error)) => fail(error),
                Err(_) => crate::workspace::wire::die("createUploadUrl panicked"),
            }
        }
        "attachments.delete" => {
            if let Some(denied) = require(session, &[OPERATE]) {
                return Some(denied);
            }
            let id = match decode::attachment_delete(payload) {
                Ok(id) => id,
                Err(reply) => return Some(reply),
            };
            let state = state.clone();
            let _ = tokio::task::spawn_blocking(move || upload::delete_pending(&state, &id)).await;
            success(Value::Null)
        }
        _ => return None,
    })
}

/// Git Bash / WSL drive paths (`C:\x`) map to this host's form through `wslpath`.
async fn to_host_drive_path(path: &str) -> String {
    if !paths::is_windows_drive_path(path) || path.contains('\0') {
        return path.to_owned();
    }
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        tokio::process::Command::new("wslpath")
            .args(["-u", path])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output(),
    )
    .await;
    let text = match output {
        Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout).into_owned(),
        _ => String::new(),
    };
    let linux = text.strip_suffix('\n').unwrap_or(&text);
    if linux.starts_with('/') {
        linux.to_owned()
    } else {
        path.to_owned()
    }
}

/// `(project_id, worktreePath)` for a thread, and the project's workspace root.
async fn thread_workspace(state: &SharedState, resource: &Value) -> Result<Option<String>, Value> {
    let thread_id = resource["threadId"].as_str().unwrap_or_default().to_owned();
    let lookup_id = thread_id.clone();
    let found = state
        .read(move |connection| {
            let thread: Option<(String, Option<String>)> = connection
                .query_row(
                    "SELECT project_id, json_extract(payload_json, '$.worktreePath')
                     FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                    [&lookup_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((project_id, worktree)) = thread else {
                return Ok(None);
            };
            let root: Option<String> = connection
                .query_row(
                    "SELECT workspace_root FROM projection_projects
                     WHERE project_id = ?1 AND deleted_at IS NULL",
                    [&project_id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(Some((worktree, root)))
        })
        .await;
    let resolution = |cause: Value| {
        issue::asset_error(
            "AssetWorkspaceContextResolutionError",
            resource,
            &[("cause", cause)],
        )
    };
    match found {
        Ok(Some((worktree, Some(root)))) => Ok(Some(worktree.unwrap_or(root))),
        Ok(Some((_, None))) => Err(issue::asset_error(
            "AssetWorkspaceContextNotFoundError",
            resource,
            &[],
        )),
        Ok(None) => Err(resolution(tagged_defect(
            "OrchestratorProjectionError",
            format!("Failed to load orchestration projection for thread {thread_id}."),
            Some(tagged_defect(
                "ProjectionStoreThreadNotFoundError",
                format!("No orchestration projection exists for thread {thread_id}."),
                None,
            )),
        ))),
        Err(error) => Err(resolution(crate::workspace::wire::error_defect(
            error.to_string(),
        ))),
    }
}

/// The `assets.createUrl` handler: which workspace a resource is read against, then `issue`.
async fn create_url(state: &SharedState, resource: Value) -> Result<Value, Value> {
    let tag = resource["_tag"].as_str().unwrap_or_default().to_owned();
    let path = resource["path"].as_str().unwrap_or_default().to_owned();
    let mut input = issue::IssueInput {
        resource: resource.clone(),
        host_path: None,
        workspace_root: None,
        project_favicon_path: None,
        tool_image: None,
    };
    match tag.as_str() {
        "media-file" => {
            input.host_path = Some(paths::expand_home(&to_host_drive_path(&path).await));
            // A network path is served only from the thread's project.
            if !paths::is_absolute(&path) || paths::is_network_path(&path) {
                input.workspace_root = thread_workspace(state, &resource).await?;
            }
        }
        "workspace-file" => input.workspace_root = thread_workspace(state, &resource).await?,
        "draft-workspace-file" => {
            input.workspace_root = resource["cwd"].as_str().map(str::to_owned);
            input.host_path = Some(if path.starts_with("~/") || path.starts_with("~\\") {
                paths::expand_home(&path)
            } else {
                to_host_drive_path(&path).await
            });
        }
        "project-favicon" => {
            let cwd = resource["cwd"].as_str().unwrap_or_default().to_owned();
            let project = state
                .read(move |connection| {
                    connection
                        .query_row(
                            "SELECT favicon_path FROM projection_projects
                             WHERE workspace_root = ?1 AND deleted_at IS NULL
                             ORDER BY created_at ASC, project_id ASC LIMIT 1",
                            [&cwd],
                            |row| row.get::<_, Option<String>>(0),
                        )
                        .optional()
                })
                .await
                .map_err(|error| {
                    issue::asset_error(
                        "AssetWorkspaceContextResolutionError",
                        &resource,
                        &[(
                            "cause",
                            crate::workspace::wire::error_defect(error.to_string()),
                        )],
                    )
                })?;
            let Some(favicon_path) = project else {
                return Err(issue::asset_error(
                    "AssetWorkspaceContextNotFoundError",
                    &resource,
                    &[],
                ));
            };
            input.project_favicon_path = favicon_path.filter(|p| !p.is_empty());
        }
        "tool-output-image" => {
            input.tool_image = tool_images::read(
                state,
                resource["threadId"].as_str().unwrap_or_default(),
                resource["itemId"].as_str().unwrap_or_default(),
                resource["index"].as_u64().unwrap_or(0),
            )
            .await
            .map_err(|error| {
                issue::asset_error(
                    "AssetWorkspaceAssetInspectionError",
                    &resource,
                    &[(
                        "cause",
                        crate::workspace::wire::error_defect(error.to_string()),
                    )],
                )
            })?;
        }
        _ => {}
    }
    let state = state.clone();
    let now = crate::time::now_ms();
    tokio::task::spawn_blocking(move || issue::issue(&state, input, now))
        .await
        .unwrap_or_else(|_| Err(json!({"_tag": "AssetWorkspaceAssetInspectionError"})))
}

/// The asset and attachment upload HTTP routes.
pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            &format!("{ASSET_ROUTE_PREFIX}/{{*rest}}"),
            get(serve::asset),
        )
        .route(&format!("{ASSET_ROUTE_PREFIX}/"), get(serve::asset))
        .route(
            &format!("{}/{{*rest}}", upload::UPLOAD_ROUTE_PREFIX),
            post(serve::upload).layer(DefaultBodyLimit::disable()),
        )
        .route(
            &format!("{}/", upload::UPLOAD_ROUTE_PREFIX),
            post(serve::upload).layer(DefaultBodyLimit::disable()),
        )
}
