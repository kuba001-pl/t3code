//! What an agent sees of a page: its text, accessibility tree and picture, with every value the
//! page itself hides behind dots left out.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use regex::Regex;
use serde_json::{Value, json};

use super::failure::{Failure, Result, detailed, execution};
use super::tab::Tab;
use super::text::{Hidden, prefix, without_data_payload, without_tree_payloads};
use super::{RENDER_SCALE, capture, lock, scripts};
use crate::browser::{Session, Size};

const TEXT_LIMIT: usize = 20_000;
const MAX_WIDTH: f64 = 1280.0;
/// Agents wait 15 s for an answer; a snapshot with its retry is done well before.
const TIMEOUT: Duration = Duration::from_secs(10);
const FRAME_ANSWER: Duration = Duration::from_secs(1);
const SECOND_READ: Duration = Duration::from_secs(2);
const PAGE_STATE: &str = "(() => {
  return {
    url: location.href,
    title: document.title,
    loading: document.readyState !== \"complete\",
    visibleText: document.body?.innerText || \"\",
  };
})()";

fn page_changed() -> Failure {
    execution("The page changed while capturing its snapshot. Take another snapshot.")
}

fn frame_unanswered() -> Failure {
    let timeout = FRAME_ANSWER.as_millis();
    detailed(
        "PreviewAutomationTimeoutError",
        format!(
            "A frame on the page didn't answer within {timeout}ms, so its content couldn't be \
             checked for hidden values. Try the snapshot again."
        ),
        json!({"timeoutMs": timeout, "pendingStages": ["frames"]}),
    )
}

/// What a snapshot is still waiting for. Stages are counted, as a retry can overlap the first
/// attempt; one that ran into its own limit no longer runs but is still the cause.
#[derive(Default)]
struct Stages(Mutex<Vec<(&'static str, usize, bool)>>);

/// Leaves its stage when dropped, also when nobody waits for it any more.
struct Running<'a>(&'a Stages, &'static str);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.change(self.1, |stage| stage.1 -= 1);
    }
}

impl Stages {
    fn change(&self, name: &'static str, change: impl FnOnce(&mut (&'static str, usize, bool))) {
        let mut stages = lock(&self.0);
        let at = stages
            .iter()
            .position(|stage| stage.0 == name)
            .unwrap_or_else(|| {
                stages.push((name, 0, false));
                stages.len() - 1
            });
        change(&mut stages[at]);
        if stages[at].1 == 0 && !stages[at].2 {
            stages.remove(at);
        }
    }

    async fn track<T>(
        &self,
        name: &'static str,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.change(name, |stage| stage.1 += 1);
        let running = Running(self, name);
        let result = work.await;
        let timed_out = result.as_ref().is_err_and(Failure::is_timeout);
        if result.is_ok() || timed_out {
            self.change(name, |stage| stage.2 = timed_out);
        }
        drop(running);
        result
    }

    fn timed_out(&self) -> Failure {
        let stages = lock(&self.0);
        let late = stages.iter().filter(|stage| stage.2);
        let running = stages.iter().filter(|stage| !stage.2);
        let pending: Vec<&str> = late.chain(running).map(|stage| stage.0).collect();
        let timeout = TIMEOUT.as_millis();
        detailed(
            "PreviewAutomationTimeoutError",
            format!("Snapshot capture timed out after {timeout}ms. Try the snapshot again."),
            json!({"timeoutMs": timeout, "pendingStages": pending}),
        )
    }
}

/// A process with frames of the page in it, whose hidden values one session reads.
struct Reader {
    /// The frame the session is of; none for the page's own.
    frame: Option<String>,
    session: Session,
    frames: Vec<String>,
}

impl Reader {
    async fn read(&self) -> Result<Vec<String>> {
        let tree = self.session.send("Page.getFrameTree", json!({})).await?;
        let ids = scripts::frame_ids(&tree);
        // A frame the page has but this session lacks would go unread.
        if ids.len() != self.frames.len() {
            return Err(page_changed());
        }
        let reads: Vec<_> = ids
            .iter()
            .map(|frame| async move {
                let world =
                    scripts::isolated_world(&self.session, Some(frame), "t3-preview").await?;
                let answer = self
                    .session
                    .send(
                        "Runtime.evaluate",
                        json!({
                            "contextId": world,
                            "expression": scripts::HIDDEN_VALUES,
                            "returnByValue": true,
                        }),
                    )
                    .await?;
                if !answer["exceptionDetails"].is_null() {
                    return Err(page_changed());
                }
                let values = answer["result"]["value"].as_array();
                Ok(values
                    .into_iter()
                    .flatten()
                    .filter_map(|value| value.as_str().map(str::to_owned))
                    .collect::<Vec<_>>())
            })
            .collect();
        let values: Result<Vec<Vec<String>>> = join_all(reads).await.into_iter().collect();
        Ok(values?.concat())
    }
}

type Values = Vec<Option<Vec<String>>>;

struct Readers {
    /// All frames of the page as they were.
    known: Vec<String>,
    readers: Vec<Reader>,
}

impl Readers {
    async fn open(tab: &Arc<Tab>) -> Self {
        let known = tab.page.frames();
        let main = tab.page.main_frame();
        let own = known
            .iter()
            .filter(|frame| Some(*frame) != main.as_ref() && tab.page.has_own_session(frame));
        let opened: Vec<_> = own
            .map(|frame| async move {
                let kept = tab
                    .state()
                    .reader_sessions
                    .iter()
                    .find(|(known, session)| known == frame && !session.is_closed())
                    .map(|(_, session)| session.clone());
                if let Some(session) = kept {
                    return Some((frame.clone(), session));
                }
                let session = tab.page.new_session_for(frame).await.ok()?;
                let mut state = tab.state();
                state
                    .reader_sessions
                    .retain(|(known, session)| known != frame && !session.is_closed());
                state.reader_sessions.push((frame.clone(), session.clone()));
                Some((frame.clone(), session))
            })
            .collect();
        let opened = join_all(opened).await;
        let owned: HashMap<String, Session> = opened.into_iter().flatten().collect();
        // A frame that refused a session of its own is read through its parent's.
        let owner = |frame: &str| {
            let mut at = Some(frame.to_owned());
            while let Some(frame) = at {
                if owned.contains_key(&frame) {
                    return Some(frame);
                }
                at = tab.page.frame_parent(&frame);
            }
            None
        };
        let mut readers = vec![Reader {
            frame: None,
            session: tab.cdp.clone(),
            frames: Vec::new(),
        }];
        readers.extend(known.iter().filter_map(|frame| {
            Some(Reader {
                frame: Some(frame.clone()),
                session: owned.get(frame)?.clone(),
                frames: Vec::new(),
            })
        }));
        for frame in &known {
            let owner = owner(frame);
            if let Some(reader) = readers.iter_mut().find(|reader| reader.frame == owner) {
                reader.frames.push(frame.clone());
            }
        }
        Self { known, readers }
    }

    /// The hidden values per reader; none where a frame's process does not answer.
    async fn read(&self, tab: &Arc<Tab>, before: Option<&Values>) -> Result<Values> {
        if tab.page.frames() != self.known {
            return Err(page_changed());
        }
        let reads: Vec<_> = self
            .readers
            .iter()
            .enumerate()
            .map(|(at, reader)| async move {
                if reader.frame.is_none() {
                    return reader.read().await.map(Some).map_err(|_| page_changed());
                }
                if before.is_some_and(|before| before[at].is_none()) {
                    return Ok(None);
                }
                let read = tokio::time::timeout(FRAME_ANSWER, reader.read()).await;
                if let Ok(Err(_)) = &read {
                    // The frame may have moved to another process; the next snapshot asks anew.
                    tab.state()
                        .reader_sessions
                        .retain(|(_, session)| !session.same(&reader.session));
                    reader.session.detach().await;
                }
                Ok(read.ok().and_then(Result::ok))
            })
            .collect();
        join_all(reads).await.into_iter().collect()
    }
}

struct Picture {
    data: String,
    full: Option<String>,
}

#[derive(Clone, Copy)]
pub struct Wanted {
    pub full: bool,
    /// Only the picture's size, for a caller that has it saved elsewhere or shows none.
    pub metadata_only: bool,
}

impl Tab {
    async fn picture(&self, wanted: Wanted, scale: f64) -> Result<Picture> {
        if wanted.metadata_only {
            // A cheap real frame still gives the size; computed from metrics it drifted.
            let data = capture::jpeg(&self.cdp, 10, capture::TIMEOUT).await?;
            return Ok(Picture { data, full: None });
        }
        let full = capture::png(&self.cdp).await?;
        if scale >= 1.0 {
            return Ok(Picture {
                data: full,
                full: None,
            });
        }
        let size = capture::scaled(capture::png_size(&full)?, scale);
        let data = capture::shrink(&self.cdp, &full, "image/png", size, None).await?;
        Ok(Picture {
            data,
            full: wanted.full.then_some(full),
        })
    }

    async fn snap(
        self: &Arc<Self>,
        wanted: Wanted,
        deadline: Instant,
        stages: &Stages,
    ) -> Result<Value> {
        let width = self.page.viewport().map_or(1280, |size| size.width);
        let scale = (MAX_WIDTH / (f64::from(width) * RENDER_SCALE)).min(1.0);
        self.refs.revoke();
        let generation = self.refs.generation();
        let readers = stages
            .track("frames", async { Ok(Readers::open(self).await) })
            .await?;
        let before = stages.track("frames", readers.read(self, None)).await?;
        // The tree lies between two reads of the hidden values, which tell whether they changed.
        let page = stages.track("page state", async {
            Ok(self.page.evaluate(PAGE_STATE).await?)
        });
        let picture = stages.track("screenshot", self.picture(wanted, scale));
        let shown = async { tokio::try_join!(page, picture) };
        let seen = async {
            let left = deadline.saturating_duration_since(Instant::now() + SECOND_READ);
            let tree = stages
                .track("accessibility tree", async {
                    let left = left.max(Duration::from_millis(1));
                    Ok(self.page.aria_snapshot(left).await?)
                })
                .await?;
            let after = stages
                .track("frames", readers.read(self, Some(&before)))
                .await?;
            // A value that changed meanwhile may be in the tree under neither reading.
            let changed = after
                .iter()
                .zip(&before)
                .any(|(after, before)| after.is_some() && after != before);
            if changed {
                return Err(page_changed());
            }
            self.refuse_unread(&readers, &after, &tree, stages).await?;
            Ok((tree, after))
        };
        // Both end before a retry, so the first attempt's pictures never delay it.
        let (shown, seen) = tokio::join!(shown, seen);
        let (tree, values) = seen?;
        let (mut page, picture) = shown?;
        if self.refs.generation() != generation {
            return Err(page_changed());
        }
        let hidden = Hidden::new(&values.into_iter().flatten().flatten().collect::<Vec<_>>());
        // Payloads go before the cut, so one crossing it leaves no start, and before masking,
        // which could hide the scheme behind dots.
        let mut tree = without_tree_payloads(&tree);
        if let Some(hidden) = &hidden {
            tree = hidden.mask_tree(&tree);
        }
        let tree = self.refs.issue(&prefix(&tree, TEXT_LIMIT), &generation);
        let text = page["visibleText"].as_str().unwrap_or_default();
        let text = hidden.map_or_else(|| text.to_owned(), |hidden| hidden.mask(text));
        page["url"] = json!(without_data_payload(
            page["url"].as_str().unwrap_or_default()
        ));
        page["visibleText"] = json!(prefix(&text, TEXT_LIMIT));
        page["accessibilityTree"] = json!(tree);
        {
            let state = self.state();
            page["consoleEntries"] = json!(state.console);
            page["networkEntries"] = json!(state.network);
            page["actionTimeline"] = json!(state.actions);
        }
        let sized = |size: Size| json!({"width": size.width, "height": size.height});
        if wanted.metadata_only {
            let size = capture::jpeg_size(&picture.data)?;
            page["screenshot"] = sized(if scale < 1.0 {
                capture::scaled(size, scale)
            } else {
                size
            });
            return Ok(page);
        }
        let size = capture::png_size(&picture.data)?;
        page["screenshot"] = json!({
            "mimeType": "image/png",
            "data": picture.data,
            "width": size.width,
            "height": size.height,
        });
        if let Some(full) = picture.full {
            let size = capture::png_size(&full)?;
            page["fullScreenshot"] =
                json!({"data": full, "width": size.width, "height": size.height});
        }
        Ok(page)
    }

    /// Frames that did not answer matter only if the tree shows what is in them.
    async fn refuse_unread(
        self: &Arc<Self>,
        readers: &Readers,
        values: &Values,
        tree: &str,
        stages: &Stages,
    ) -> Result<()> {
        static FILLED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?m)^\s*- iframe (?:\[active\] )?\[ref=(\S+?)\].*:$")
                .expect("valid pattern")
        });
        let unread: Vec<&String> = readers
            .readers
            .iter()
            .zip(values)
            .filter(|(_, values)| values.is_none())
            .flat_map(|(reader, _)| &reader.frames)
            .collect();
        if unread.is_empty() {
            return Ok(());
        }
        for found in FILLED.captures_iter(tree) {
            let selector = format!("aria-ref={}", &found[1]);
            let frame = stages
                .track("frames", async {
                    Ok(self.page.content_frame(&selector, SECOND_READ).await?)
                })
                .await?;
            if frame.is_some_and(|frame| unread.contains(&&frame)) {
                return Err(frame_unanswered());
            }
        }
        Ok(())
    }

    pub async fn snapshot(self: &Arc<Self>, wanted: Wanted) -> Result<Value> {
        let deadline = Instant::now() + TIMEOUT;
        let stages = Stages::default();
        let turn = self.snapshots.fetch_add(1, Ordering::Relaxed) + 1;
        let captured = async {
            match self.snap(wanted, deadline, &stages).await {
                // A retry after the next snapshot began would revoke that one's refs.
                Err(_)
                    if Instant::now() < deadline
                        && self.snapshots.load(Ordering::Relaxed) == turn =>
                {
                    self.snap(wanted, deadline, &stages).await
                }
                snapped => snapped,
            }
        };
        match tokio::time::timeout(TIMEOUT, captured).await {
            Err(_) => Err(stages.timed_out()),
            Ok(Err(failure)) if failure.is_timeout() => Err(stages.timed_out()),
            Ok(snapped) => snapped,
        }
    }
}
