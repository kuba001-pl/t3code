//! Taking a page somewhere and waiting until it is there.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::connection::lock;
use super::dom::{Progress, limited};
use super::error::{Error, Kind, Result};
use super::frames::{Lifecycle, Navigation, World};
use super::page::Page;

/// `completeUserURL`
fn completed(url: &str) -> String {
    if url.starts_with("localhost") || url.starts_with("127.0.0.1") {
        format!("http://{url}")
    } else {
        url.to_owned()
    }
}

fn failure(navigation: &Navigation) -> Option<Error> {
    let message = navigation.error.clone()?;
    Some(Error::new(
        Kind::Aborted(navigation.document.clone().flatten()),
        message,
    ))
}

impl Page {
    fn mark(&self) -> Result<(String, u64)> {
        let state = lock(&self.state);
        if state.closed {
            return Err(Error::closed());
        }
        let main = state.tree.main.clone().ok_or_else(Error::closed)?;
        Ok((main, state.tree.order))
    }

    async fn navigated(
        &self,
        after: u64,
        matches: impl Fn(&Navigation) -> bool,
    ) -> Result<Navigation> {
        self.wait(|state| {
            if state.closed {
                return Some(Err(Error::closed()));
            }
            let main = state.tree.main.clone()?;
            state
                .tree
                .navigation_after(after, |navigation| {
                    navigation.frame == main && matches(navigation)
                })
                .map(Ok)
        })
        .await
    }

    async fn reached(&self, until: Lifecycle) -> Result<()> {
        self.wait(|state| {
            if state.closed {
                return Some(Err(Error::closed()));
            }
            state
                .tree
                .main_frame()
                .is_some_and(|main| main.reached.contains(&until))
                .then_some(Ok(()))
        })
        .await
    }

    pub async fn goto(
        self: &Arc<Self>,
        url: &str,
        until: Lifecycle,
        timeout: Duration,
    ) -> Result<()> {
        let progress = &Progress::new(timeout);
        limited("page.goto", progress, async {
            let url = completed(url);
            let (main, before) = self.mark()?;
            let answer = self
                .session
                .send(
                    "Page.navigate",
                    json!({"url": url, "frameId": main, "referrerPolicy": "unsafeUrl"}),
                )
                .await?;
            let document = answer["loaderId"].as_str().map(str::to_owned);
            if answer["isDownload"] == true {
                return Err(Error::new(Kind::Aborted(document), "Download is starting"));
            }
            if let Some(error) = answer["errorText"]
                .as_str()
                .filter(|error| !error.is_empty())
            {
                return Err(Error::new(
                    Kind::Aborted(document),
                    format!("{error} at {url}"),
                ));
            }
            let Some(document) = document else {
                self.navigated(before, |navigation| navigation.document.is_none())
                    .await?;
                return self.reached(until).await;
            };
            let own = |navigation: &Navigation| {
                navigation.document.as_ref().and_then(Option::as_deref) == Some(&document)
            };
            let arrived = self
                .navigated(before, |navigation| {
                    navigation.document.is_some() && (own(navigation) || navigation.error.is_none())
                })
                .await?;
            if !own(&arrived) {
                return Err(Error::new(
                    Kind::Aborted(Some(document.clone())),
                    format!(
                        "Navigation to \"{url}\" is interrupted by another navigation to \"{}\"",
                        arrived.url
                    ),
                ));
            }
            if let Some(error) = failure(&arrived) {
                return Err(error);
            }
            self.reached(until).await
        })
        .await
    }

    async fn arrive(&self, before: u64, new_document: bool, until: Lifecycle) -> Result<()> {
        let arrived = self
            .navigated(before, |navigation| {
                navigation.error.is_some() || !new_document || navigation.document.is_some()
            })
            .await?;
        match failure(&arrived) {
            Some(error) => Err(error),
            None => self.reached(until).await,
        }
    }

    pub async fn reload(self: &Arc<Self>, until: Lifecycle, timeout: Duration) -> Result<()> {
        let progress = &Progress::new(timeout);
        limited("page.reload", progress, async {
            let (_, before) = self.mark()?;
            self.session.send("Page.reload", json!({})).await?;
            self.arrive(before, true, until).await
        })
        .await
    }

    async fn step(&self, by: i64, until: Lifecycle) -> Result<bool> {
        let (_, before) = self.mark()?;
        let history = self
            .session
            .send("Page.getNavigationHistory", json!({}))
            .await?;
        let entry = history["currentIndex"]
            .as_i64()
            .and_then(|current| usize::try_from(current + by).ok())
            .and_then(|index| history["entries"].get(index));
        let Some(id) = entry.map(|entry| &entry["id"]).filter(|id| !id.is_null()) else {
            return Ok(false);
        };
        self.session
            .send("Page.navigateToHistoryEntry", json!({"entryId": id}))
            .await?;
        self.arrive(before, false, until).await?;
        Ok(true)
    }

    /// Whether there was a page to go back to.
    pub async fn go_back(self: &Arc<Self>, until: Lifecycle, timeout: Duration) -> Result<bool> {
        let progress = &Progress::new(timeout);
        limited("page.goBack", progress, self.step(-1, until)).await
    }

    pub async fn go_forward(self: &Arc<Self>, until: Lifecycle, timeout: Duration) -> Result<bool> {
        let progress = &Progress::new(timeout);
        limited("page.goForward", progress, async {
            self.step(1, until).await
        })
        .await
    }

    pub async fn wait_for_load_state(
        self: &Arc<Self>,
        until: Lifecycle,
        timeout: Duration,
    ) -> Result<()> {
        let progress = &Progress::new(timeout);
        limited("page.waitForLoadState", progress, async {
            self.reached(until).await
        })
        .await
    }

    /// The title, or what is on its way while the page cannot answer.
    pub async fn title(&self) -> String {
        let stalled = self.wait(|state| {
            let loading = state
                .tree
                .main_frame()
                .is_some_and(|main| main.pending.is_some());
            (state.closed || loading || !state.dialogs.is_empty()).then_some(())
        });
        let title = tokio::select! {
            biased;
            () = stalled => None,
            title = self.evaluate_in(World::Utility, "document.title") => title.ok(),
        };
        if let Some(title) = title {
            return title.as_str().unwrap_or_default().to_owned();
        }
        let state = lock(&self.state);
        state
            .tree
            .main_frame()
            .and_then(|main| main.pending.as_ref()?.request.as_ref())
            .and_then(|id| state.requests.get(id))
            .map_or_else(String::new, |request| format!("Loading {}", request.url))
    }
}
