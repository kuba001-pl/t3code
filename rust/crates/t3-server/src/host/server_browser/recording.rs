//! Recordings of a tab: a page of our own encodes the frames Chromium casts.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::actions::Phase;
use super::control::{Chain, Turn, start};
use super::failure::{Failure, Result, execution, operation};
use super::tab::Tab;
use super::{capture, lock, scripts};
use crate::browser::{DownloadHandle, Page, PageEvent, Point, Session};
use crate::time::now_iso;

/// What a message may attach.
pub const MAX_BYTES: u64 = 50 * 1024 * 1024;
/// Videos from this size leave the browser as a download rather than through its protocol.
const EXPORT_MIN_BYTES: u64 = 8 * 1024 * 1024;
const EXPORT_TIMEOUT: Duration = Duration::from_secs(5);
const QUALITY: u32 = 90;
const SETTLE: Duration = Duration::from_secs(2);
const GLIDE: Duration = Duration::from_millis(300);
const CURSOR_MOVE: Duration = Duration::from_millis(160);
const CLICK_LEAD: Duration = Duration::from_millis(40);

struct Frame {
    data: String,
    width: u32,
}

#[derive(Default)]
struct Delivery {
    /// The newest frame, waiting for the encoder.
    next: Option<Frame>,
    running: bool,
}

pub struct Recording {
    pub encoder: Arc<Page>,
    pub started_at: String,
    session: Session,
    casting: Chain,
    delivery: Mutex<Delivery>,
    idle: watch::Sender<bool>,
}

fn screencast() -> Value {
    json!({"format": "jpeg", "quality": QUALITY, "everyNthFrame": 1})
}

/// A stalled viewer or recording keeps its own late answer; the capture goes on without it.
async fn settle(pending: Vec<Turn>) -> bool {
    tokio::time::timeout(SETTLE, join_all(pending))
        .await
        .is_ok()
}

async fn encode(encoder: &Page, data: &str, width: u32) -> crate::browser::Result<bool> {
    let script = format!("__t3Recorder.frame({}, {width})", json!(data));
    Ok(encoder.evaluate(&script).await? == true)
}

impl Recording {
    fn cast(self: &Arc<Self>, frame: Frame) {
        {
            let mut delivery = lock(&self.delivery);
            // Chromium withholds frames while acknowledgements are outstanding, so a slow encoder
            // skips to the newest frame instead.
            delivery.next = Some(frame);
            if delivery.running {
                return;
            }
            delivery.running = true;
        }
        self.idle.send_replace(false);
        let recording = self.clone();
        tokio::spawn(async move {
            loop {
                let next = {
                    let mut delivery = lock(&recording.delivery);
                    let next = delivery.next.take();
                    delivery.running = next.is_some();
                    next
                };
                let Some(Frame { data, width }) = next else {
                    break;
                };
                let accepted = encode(&recording.encoder, &data, width)
                    .await
                    .unwrap_or(true);
                if !accepted {
                    lock(&recording.delivery).next = None;
                    let _ = recording
                        .session
                        .send("Page.stopScreencast", json!({}))
                        .await;
                }
            }
            recording.idle.send_replace(true);
        });
    }

    async fn delivered(&self) {
        let _ = self.idle.subscribe().wait_for(|idle| *idle).await;
    }

    async fn close(&self) {
        let (session, encoder) = (self.session.clone(), self.encoder.clone());
        settle(vec![
            start(async move { session.detach().await }, ()),
            start(async move { drop(encoder.context().close().await) }, ()),
        ])
        .await;
    }
}

impl Tab {
    /// Runs `work` alone with the tab's picture. It goes on when nobody waits for it.
    pub async fn with_capture<T: Clone + Send + Sync + 'static>(
        self: &Arc<Self>,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let tab = self.clone();
        let closed = || Failure::Other("The preview tab closed.".into());
        start(
            async move {
                let _turn = tab.capture.lock().await;
                if tab.state().closing {
                    return Err(closed());
                }
                work.await
            },
            Err(closed()),
        )
        .await
    }

    /// Pointer positions are page pixels, so zoom shrinks the width they are scaled against.
    fn recorded_width(&self) -> u32 {
        self.layout_size().map_or(1280, |size| size.width)
    }

    pub async fn start_recording(self: &Arc<Self>) -> Result<Arc<Recording>> {
        self.state().recording_starts += 1;
        let tab = self.clone();
        let started = self
            .with_capture(async move { tab.begin_recording().await })
            .await;
        self.state().recording_starts -= 1;
        started
    }

    async fn begin_recording(self: &Arc<Self>) -> Result<Arc<Recording>> {
        if let Some(recording) = self.state().recording.clone() {
            return Ok(recording);
        }
        let encoder = self.server.contexts.scratch_page().await?;
        let mut session = None;
        let started = self.set_up_recording(&encoder, &mut session).await;
        if started.is_err() {
            let _ = encoder.context().close().await;
            if let Some(session) = session {
                session.detach().await;
            }
        }
        started
    }

    async fn set_up_recording(
        self: &Arc<Self>,
        encoder: &Arc<Page>,
        opened: &mut Option<Session>,
    ) -> Result<Arc<Recording>> {
        let frame_rate = self.server.profiles.recording_frame_rate();
        encoder.evaluate(&scripts::recorder(frame_rate)).await?;
        // A page at rest casts nothing, and a stop right after this still needs a frame.
        let width = self.recorded_width();
        let first = capture::jpeg(&self.cdp, QUALITY, capture::TIMEOUT).await?;
        encode(encoder, &first, width).await?;
        let session = self.page.new_session().await?;
        *opened = Some(session.clone());
        let recording = Arc::new(Recording {
            encoder: encoder.clone(),
            started_at: now_iso(),
            session: session.clone(),
            casting: Chain::default(),
            delivery: Mutex::default(),
            idle: watch::Sender::new(true),
        });
        let (tab, own) = (Arc::downgrade(self), Arc::downgrade(&recording));
        let acknowledging = session.clone();
        session.listen(move |method, params| {
            if method != "Page.screencastFrame" {
                return;
            }
            drop(acknowledging.post(
                "Page.screencastFrameAck",
                json!({"sessionId": params["sessionId"]}),
            ));
            if let (Some(tab), Some(recording)) = (tab.upgrade(), own.upgrade()) {
                recording.cast(Frame {
                    data: params["data"].as_str().unwrap_or_default().to_owned(),
                    width: tab.recorded_width(),
                });
            }
        });
        session.send("Page.startScreencast", screencast()).await?;
        let mut state = self.state();
        if state.closing {
            return Err(Failure::Other(
                "The tab closed while the recording started.".into(),
            ));
        }
        state.recording = Some(recording.clone());
        Ok(recording)
    }

    /// Restarts queue behind any stop Chromium has not answered, even when nobody waits for it.
    fn cast_recording(self: &Arc<Self>, recording: &Arc<Recording>, paused: bool) -> Turn {
        let (tab, own) = (self.clone(), recording.clone());
        recording.casting.push(async move {
            {
                let state = tab.state();
                let current = state
                    .recording
                    .as_ref()
                    .is_some_and(|known| Arc::ptr_eq(known, &own));
                if !current || (!paused && state.capturing > 0) {
                    return;
                }
            }
            let _ = if paused {
                own.session.send("Page.stopScreencast", json!({})).await
            } else {
                own.session.send("Page.startScreencast", screencast()).await
            };
        })
    }

    /// Runs `work` while no screencast asks the page for frames, which would starve a capture.
    pub async fn with_screencasts_paused<T: Clone + Send + Sync + 'static>(
        self: &Arc<Self>,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let tab = self.clone();
        self.with_capture(async move {
            tab.state().capturing += 1;
            let recording = tab.state().recording.clone();
            let mut pausing: Vec<Turn> = tab
                .viewers()
                .iter()
                .map(super::viewer::Viewer::pause)
                .collect();
            pausing.extend(
                recording
                    .as_ref()
                    .map(|recording| tab.cast_recording(recording, true)),
            );
            settle(pausing).await;
            let result = work.await;
            tab.state().capturing -= 1;
            let mut resuming: Vec<Turn> = tab
                .viewers()
                .iter()
                .map(super::viewer::Viewer::resume)
                .collect();
            resuming.extend(
                recording
                    .as_ref()
                    .map(|recording| tab.cast_recording(recording, false)),
            );
            settle(resuming).await;
            result
        })
        .await
    }

    pub async fn stop_recording(self: &Arc<Self>) -> Result<Value> {
        let tab = self.clone();
        self.with_capture(async move {
            let Some(recording) = tab.state().recording.clone() else {
                return Err(operation(
                    "PreviewAutomationRecordingNotActiveError",
                    "No recording is active for this tab.",
                ));
            };
            let finished = tab.finish_recording(&recording).await;
            // Gone before the clean-up, so a restart still queued cannot revive it.
            tab.state().recording = None;
            recording.close().await;
            finished
        })
        .await
    }

    async fn finish_recording(self: &Arc<Self>, recording: &Arc<Recording>) -> Result<Value> {
        if !settle(vec![self.cast_recording(recording, true)]).await {
            return Err(execution(
                "The recording's screencast stop timed out; the recording was discarded.",
            ));
        }
        recording.delivered().await;
        let open = {
            let state = self.state();
            !state.closing && state.dialog.is_none()
        };
        // A screencast can miss the last paint when the page goes idle.
        if open {
            let width = self.recorded_width();
            if let Some(last) = capture::last_frame(&self.cdp, QUALITY).await {
                let _ = encode(&recording.encoder, &last, width).await;
            }
        }
        let video = recording.encoder.evaluate("__t3Recorder.stop()").await?;
        let bytes = video["bytes"].as_u64().unwrap_or_default();
        // Checked before the transfer, so an oversized video never lands in this process.
        if bytes > MAX_BYTES {
            return Err(operation(
                "PreviewAutomationRecordingTooLargeError",
                "The recording is larger than the attachment limit.",
            ));
        }
        let Some(mime_type) = video["mimeType"].as_str().filter(|_| bytes > 0) else {
            return Err(execution("The recording captured no frames."));
        };
        let extension = if mime_type.starts_with("video/mp4") {
            "mp4"
        } else {
            "webm"
        };
        let id = format!("pending-{}-{extension}", uuid::Uuid::new_v4());
        let folder = &self.server.attachments;
        let path = folder.join(format!("{id}.{extension}"));
        let io = |error: std::io::Error| Failure::Other(error.to_string());
        tokio::fs::create_dir_all(folder).await.map_err(io)?;
        if bytes >= EXPORT_MIN_BYTES {
            let staged = folder.join(format!("{id}.{extension}.partial"));
            let exported = export(&recording.encoder, &staged, bytes).await;
            let moved = match exported {
                Ok(()) => tokio::fs::rename(&staged, &path).await.map_err(io),
                Err(error) => Err(error),
            };
            if moved.is_err() {
                let _ = tokio::fs::remove_file(&staged).await;
            }
            moved?;
        } else {
            let mut data = Vec::with_capacity(bytes as usize);
            for index in 0..video["count"].as_u64().unwrap_or_default() {
                let script = format!("__t3Recorder.chunk({index})");
                let chunk = recording.encoder.evaluate(&script).await?;
                let chunk = STANDARD.decode(chunk.as_str().unwrap_or_default());
                data.extend(chunk.map_err(|error| Failure::Other(error.to_string()))?);
            }
            if data.len() as u64 != bytes {
                return Err(Failure::Other(
                    "The recording transfer is incomplete.".into(),
                ));
            }
            tokio::fs::write(&path, data).await.map_err(io)?;
        }
        Ok(json!({
            "id": id,
            "tabId": self.tab_id,
            "path": path,
            "mimeType": mime_type.split(';').next(),
            "sizeBytes": bytes,
            "createdAt": now_iso(),
            "uploadedAttachmentId": id,
        }))
    }

    /// Shows where the agent is about to act, and waits until the cursor is there.
    pub async fn point_at(self: &Arc<Self>, point: Point, phase: Phase) {
        let encoder = self
            .state()
            .recording
            .as_ref()
            .map(|recording| recording.encoder.clone());
        let watched = self.viewers().iter().any(|viewer| !viewer.is_paused());
        if !watched && encoder.is_none() {
            return;
        }
        let show = |click: bool| {
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1;
            for viewer in self.viewers() {
                if !viewer.is_paused() {
                    viewer.tell(json!({
                        "type": "pointer",
                        "phase": if click { "click" } else { "move" },
                        "x": point.x,
                        "y": point.y,
                        "sequence": sequence,
                    }));
                }
            }
            let encoder = encoder.clone();
            start(
                async move {
                    if let Some(encoder) = encoder {
                        let script =
                            format!("__t3Recorder?.cursor({}, {}, {click})", point.x, point.y);
                        let _ = encoder.evaluate(&script).await;
                    }
                },
                (),
            )
        };
        // Recorded, the click waits until the cursor has glided there, which begins once the
        // encoder's page answers. One that is closing or stalled never does.
        let glide = if encoder.is_some() {
            GLIDE
        } else {
            CURSOR_MOVE
        };
        let _ = tokio::time::timeout(glide, show(false)).await;
        tokio::time::sleep(glide).await;
        if phase == Phase::Click {
            drop(show(true));
            tokio::time::sleep(CLICK_LEAD).await;
        }
    }
}

async fn export(encoder: &Arc<Page>, target: &std::path::Path, bytes: u64) -> Result<()> {
    let (sender, mut downloads) = tokio::sync::mpsc::unbounded_channel::<DownloadHandle>();
    encoder.on_event(move |_, event| {
        if let PageEvent::Download(download) = event {
            let _ = sender.send(download);
        }
    });
    encoder.evaluate("__t3Recorder.download()").await?;
    let download = tokio::time::timeout(EXPORT_TIMEOUT, downloads.recv())
        .await
        .ok()
        .flatten()
        .ok_or_else(|| Failure::Other("The recording did not download in time.".into()))?;
    download.save_as(target).await?;
    let size = tokio::fs::metadata(target)
        .await
        .map_or(0, |saved| saved.len());
    if size != bytes {
        return Err(Failure::Other(
            "The recording download is incomplete.".into(),
        ));
    }
    Ok(())
}
