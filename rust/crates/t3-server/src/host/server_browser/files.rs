//! Files that leave and enter a tab: downloads, file pickers and copied text.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::failure::{Failure, Result, execution};
use super::scripts::{self, CLIPBOARD_WORLD};
use super::tab::{NAVIGATION_TIMEOUT, Tab};
use super::text::{prefix, reported_url};
use crate::browser::{self, DownloadHandle, FileChooser, FilePayload, Session};
use crate::time::now_iso;

const DOWNLOADS: usize = 20;
const DOWNLOAD_MAX: u64 = 1024 * 1024 * 1024;

#[derive(Clone)]
pub struct Download {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub url: String,
    pub completed_at: String,
}

/// An open file picker, and the viewer that was asked for its files.
pub struct Chooser {
    pub id: String,
    pub chooser: FileChooser,
    pub accept: String,
    pub offered_to: Option<String>,
}

#[cfg(unix)]
async fn restrict(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).await
}

#[cfg(not(unix))]
async fn restrict(_: &Path, _: u32) -> std::io::Result<()> {
    Ok(())
}

/// Keeps what a copy or cut key takes, in a world the page cannot reach: the browser shares its
/// clipboard between all contexts.
pub async fn record_copies(session: &Session) -> browser::Result<()> {
    // Scripts for new documents run only while this session's Page domain is on.
    session.send("Page.enable", json!({})).await?;
    session
        .send(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({
                "source": scripts::CLIPBOARD,
                "worldName": CLIPBOARD_WORLD,
                "runImmediately": true,
            }),
        )
        .await?;
    Ok(())
}

async fn take_copies(session: &Session, since: u64, until: u64) -> Vec<String> {
    let Ok(tree) = session.send("Page.getFrameTree", json!({})).await else {
        return Vec::new();
    };
    let copies = scripts::frame_ids(&tree)
        .into_iter()
        .map(|frame| async move {
            let world = scripts::isolated_world(session, Some(&frame), CLIPBOARD_WORLD).await?;
            session
                .send(
                    "Runtime.evaluate",
                    json!({
                        "contextId": world,
                        "expression": format!("globalThis.takeCopy?.({since}, {until})"),
                        "returnByValue": true,
                    }),
                )
                .await
        });
    join_all(copies)
        .await
        .into_iter()
        .filter_map(|copy| Some(copy.ok()?["result"]["value"].as_str()?.to_owned()))
        .collect()
}

impl Tab {
    /// Tab ids are opaque; hashing keeps them out of the path.
    pub fn download_folder(&self) -> PathBuf {
        let digest = Sha256::digest(format!("{}\0{}", self.thread_id, self.tab_id));
        let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        self.server.downloads.join(name)
    }

    pub async fn save_download(self: Arc<Self>, download: DownloadHandle) {
        let id = uuid::Uuid::new_v4().to_string();
        let path = self.download_folder().join(&id);
        let navigation = self
            .state()
            .aborted
            .take_if(|aborted| aborted.url == download.url())
            .map(|aborted| aborted.generation);
        let offered = match self.keep(&download, &id, &path).await {
            Ok(saved) => saved,
            Err(error) => {
                let _ = tokio::fs::remove_file(&path).await;
                eprintln!("server preview download failed: {}", error.message());
                None
            }
        };
        if let Some(saved) = &offered {
            let in_tab =
                navigation == Some(self.state().generation) && self.page.url() == "about:blank";
            if !in_tab && let Some(controller) = self.controller() {
                controller.tell(json!({
                    "type": "download",
                    "id": id,
                    "fileName": saved.name,
                    "sizeBytes": saved.size,
                }));
            }
        }
        if let Some(generation) = navigation
            && !self.state().closing
        {
            let offered = offered.map(|saved| json!({"id": saved.id, "fileName": saved.name}));
            self.settle_aborted(generation, download.url(), offered);
        }
        // Profiles stay open and would keep the original.
        download.delete().await;
    }

    async fn keep(
        &self,
        download: &DownloadHandle,
        id: &str,
        path: &Path,
    ) -> Result<Option<Download>> {
        if download.failure().await.is_some() {
            return Ok(None);
        }
        let io = |error: std::io::Error| Failure::Other(error.to_string());
        let folder = self.download_folder();
        tokio::fs::create_dir_all(&folder).await.map_err(io)?;
        restrict(&folder, 0o700).await.map_err(io)?;
        download.save_as(path).await?;
        restrict(path, 0o600).await.map_err(io)?;
        let size = tokio::fs::metadata(path).await.map_err(io)?.len();
        if self.state().closing || size > DOWNLOAD_MAX {
            let _ = tokio::fs::remove_file(path).await;
            return Ok(None);
        }
        let name = prefix(download.suggested_filename(), 255);
        let saved = Download {
            id: id.to_owned(),
            name: if name.is_empty() {
                "download".into()
            } else {
                name
            },
            path: path.to_owned(),
            size,
            url: reported_url(download.url()),
            completed_at: now_iso(),
        };
        let evicted: Vec<Download> = {
            let downloads = &mut self.state().downloads;
            downloads.push(saved.clone());
            let over = downloads.len().saturating_sub(DOWNLOADS);
            downloads.drain(..over).collect()
        };
        for old in evicted {
            let _ = tokio::fs::remove_file(old.path).await;
        }
        Ok(Some(saved))
    }

    pub async fn offer_chooser(&self, chooser: FileChooser) {
        let previous = self.state().chooser.clone();
        let Some(accept) = chooser.accept().await else {
            return;
        };
        if previous.is_some() {
            self.close_chooser();
        }
        self.state().chooser = Some(Arc::new(Chooser {
            id: uuid::Uuid::new_v4().to_string(),
            chooser,
            accept: prefix(&accept, 1024),
            offered_to: None,
        }));
        self.push_chooser();
    }

    /// Withdraws the picker once its document is gone.
    pub fn check_chooser(self: &Arc<Self>) {
        let Some(open) = self.state().chooser.clone() else {
            return;
        };
        let tab = self.clone();
        tokio::spawn(async move {
            if open.chooser.accept().await.is_none() && tab.is_open(&open) {
                tab.close_chooser();
            }
        });
    }

    fn is_open(&self, chooser: &Arc<Chooser>) -> bool {
        self.state()
            .chooser
            .as_ref()
            .is_some_and(|open| Arc::ptr_eq(open, chooser))
    }

    /// Asks whoever controls the tab for the files.
    pub fn push_chooser(&self) {
        let Some(controller) = self.controller() else {
            return;
        };
        let (withdrawn, open) = {
            let mut state = self.state();
            let Some(open) = state.chooser.clone() else {
                return;
            };
            if open.offered_to.as_ref() == Some(&controller.id) {
                (None, open)
            } else {
                let offered = Arc::new(Chooser {
                    id: uuid::Uuid::new_v4().to_string(),
                    chooser: open.chooser.clone(),
                    accept: open.accept.clone(),
                    offered_to: Some(controller.id.clone()),
                });
                state.chooser = Some(offered.clone());
                let withdrawn = open.offered_to.is_some().then(|| open.id.clone());
                (withdrawn, offered)
            }
        };
        if let Some(id) = withdrawn {
            self.tell_all(&json!({"type": "fileChooserClosed", "id": id}));
        }
        controller.tell(json!({
            "type": "fileChooser",
            "id": open.id,
            "multiple": open.chooser.multiple,
            "accept": open.accept,
        }));
    }

    fn tell_all(&self, message: &Value) {
        for viewer in self.viewers() {
            viewer.tell(message.clone());
        }
    }

    fn close_chooser(&self) {
        let open = self.state().chooser.take();
        if let Some(open) = open {
            self.tell_all(&json!({"type": "fileChooserClosed", "id": open.id}));
        }
    }

    /// A viewer's files for the picker `id`; false when it is no longer that viewer's to answer.
    pub async fn answer_chooser(&self, id: &str, files: &[FilePayload]) -> Result<bool> {
        let Some(open) = self.state().chooser.clone() else {
            return Ok(false);
        };
        if open.id != id
            || open.offered_to.is_none()
            || open.offered_to != self.control.controller()
        {
            return Ok(false);
        }
        if !files.is_empty() {
            let count = if open.chooser.multiple {
                files.len()
            } else {
                1
            };
            open.chooser.set_files(&files[..count]).await?;
        }
        if self.is_open(&open) {
            self.close_chooser();
        }
        Ok(true)
    }

    pub async fn upload(&self, input: &Value) -> Result<()> {
        let paths: Vec<String> = input["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|path| path.as_str().map(str::to_owned))
            .collect();
        if let Some(relative) = paths.iter().find(|path| !Path::new(path).is_absolute()) {
            return Err(execution(format!(
                "Upload paths must be absolute: {relative}"
            )));
        }
        let timeout = input["timeoutMs"]
            .as_u64()
            .map_or(NAVIGATION_TIMEOUT, Duration::from_millis);
        if let Some(selector) = self.refs.selector(input)? {
            self.page
                .set_input_files(&selector, &paths, timeout)
                .await?;
            return Ok(());
        }
        let Some(open) = self.state().chooser.clone() else {
            return Err(execution(
                "No file picker is open. Click the page's upload control first, or pass the file \
                 input's locator.",
            ));
        };
        if paths.len() > 1 && !open.chooser.multiple {
            return Err(execution("This file picker accepts one file."));
        }
        if !paths.is_empty() {
            open.chooser.set_paths(&paths, timeout).await?;
        }
        if self.is_open(&open) {
            self.close_chooser();
        }
        Ok(())
    }

    /// Frames in a process of their own need their own recording of copies.
    pub fn record_frame_copies(self: &Arc<Self>, frame: String) {
        let known = |tab: &Self| {
            let state = tab.state();
            state
                .frame_sessions
                .iter()
                .any(|(known, _)| *known == frame)
        };
        if !self.page.has_own_session(&frame)
            || self.page.main_frame().as_ref() == Some(&frame)
            || known(self)
        {
            return;
        }
        let tab = self.clone();
        tokio::spawn(async move {
            let Ok(session) = tab.page.new_session_for(&frame).await else {
                return;
            };
            let taken = {
                let sessions = &mut tab.state().frame_sessions;
                let taken = sessions.iter().any(|(known, _)| *known == frame);
                if !taken {
                    sessions.push((frame.clone(), session.clone()));
                }
                taken
            };
            if taken {
                session.detach().await;
                return;
            }
            let (weak, own) = (Arc::downgrade(&tab), session.clone());
            session.on_close(move || {
                let Some(tab) = weak.upgrade() else { return };
                let count = {
                    let sessions = &mut tab.state().frame_sessions;
                    let before = sessions.len();
                    sessions.retain(|(_, known)| !known.same(&own));
                    before - sessions.len()
                };
                // The frame may only have moved to another process.
                if count > 0 {
                    tab.record_frame_copies(frame.clone());
                }
            });
            let _ = record_copies(&session).await;
        });
    }

    /// The text a copy key pressed in this span of time took, from whichever frame had it.
    pub async fn copied_text(&self, since: u64, until: u64) -> Option<String> {
        let mut sessions = vec![self.cdp.clone()];
        sessions.extend(
            self.state()
                .frame_sessions
                .iter()
                .map(|(_, session)| session.clone()),
        );
        let copies = sessions
            .iter()
            .map(|session| take_copies(session, since, until));
        join_all(copies)
            .await
            .into_iter()
            .flatten()
            .find(|text| !text.is_empty())
    }
}
