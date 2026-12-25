//! Threads whose messages match what is typed (`useCommandPaletteThreadItems`,
//! `state/threadSearch.ts`): every connected machine is asked, and the rows shown keep their
//! places when a slower one answers.

use std::time::Duration;

use gpui_kit::{App, Context, Entity, Task};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::{ServerKey, ThreadShell};

use super::search::{self, Query};
use super::{Act, Detail, Item, Palette, View, location};
use crate::i18n::t;
use crate::session::Session;

/// `THREAD_SEARCH_DEBOUNCE_MS`, `THREAD_SEARCH_MULTI_ENV_DEBOUNCE_MS`.
const DEBOUNCE: Duration = Duration::from_millis(120);
const DEBOUNCE_SEVERAL: Duration = Duration::from_millis(180);
/// `THREAD_SEARCH_SETTLE_MS`: how long after the first answer the rows may change places.
const SETTLE: Duration = Duration::from_millis(250);
/// `THREAD_SEARCH_QUERY_MAX_LENGTH`.
const LONGEST: usize = 200;

#[derive(Clone)]
pub struct Hit {
    pub thread: ThreadId,
    pub user: bool,
    pub snippet: String,
    pub message: Option<String>,
    pub at: Option<String>,
    pub quality: f64,
    pub hits: f64,
}

impl Hit {
    fn read(value: &Value) -> Option<Self> {
        let text = |name: &str| value[name].as_str().map(str::to_owned);
        Some(Self {
            thread: text("threadId")?,
            user: value["source"] == "user",
            snippet: text("snippet")?,
            message: text("messageId"),
            at: text("messageCreatedAt"),
            quality: value["quality"].as_f64().unwrap_or(1.),
            hits: value["hits"].as_f64().unwrap_or(1.),
        })
    }
}

impl Hit {
    pub fn hint(&self, query: &str) -> search::Hint {
        search::Hint {
            label: if self.user { t("You") } else { t("Agent") },
            message: Some(self.user),
            ranges: search::snippet_ranges(&self.snippet, query),
            text: self.snippet.clone(),
        }
    }

    pub fn find_at(&self, query: &str) -> FindAt {
        search::find_at(self, query)
    }
}

/// Where find starts in the thread a message row opens (`PendingThreadFind`).
#[derive(Clone)]
pub struct FindAt {
    pub query: String,
    pub message: Option<String>,
    /// The text before and after the match (`ThreadSearchNear`).
    pub near: Option<Value>,
}

#[derive(Default)]
pub struct Messages {
    /// What is typed, and what the hits answer.
    wanted: String,
    query: String,
    hits: Vec<Hit>,
    /// The threads in the order last shown, and how many of them are on screen.
    order: Vec<ThreadId>,
    shown: usize,
    waiting: usize,
    asked: usize,
    failures: usize,
    settled: bool,
    tasks: Vec<Task<()>>,
}

impl Messages {
    pub fn pending(&self) -> bool {
        self.waiting > 0
    }

    pub fn failed(&self) -> bool {
        self.asked > 0 && self.failures == self.asked
    }

    /// What the hits answer.
    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn shown(&self) -> impl Iterator<Item = &Hit> {
        let shown = self.order.iter().take(self.shown);
        shown.filter_map(|id| self.hits.iter().find(|hit| hit.thread == *id))
    }
}

/// A list that shows the threads whose messages match.
pub trait Host: Sized + 'static {
    /// The most rows it shows, and the most a slower machine's matches may add.
    const LIMIT: usize;
    const LATE_ROOM: usize;
    /// Threads picked for the same words before come first.
    const PICKS: bool;
    fn session(&self) -> &Entity<Session>;
    fn messages(&mut self) -> &mut Messages;
    /// The user moved through the rows, which keep their places from then on.
    fn interacted(&self) -> bool;
    /// Threads the list leaves out.
    fn takes(&self, thread: &ThreadShell) -> bool;
}

/// Looks for what is typed once typing rests.
pub fn look<H: Host>(host: &mut H, typed: &str, cx: &mut Context<H>) {
    let wanted: String = typed.trim().chars().take(LONGEST).collect();
    if !search::searches_messages(&wanted) {
        *host.messages() = Messages::default();
        return;
    }
    if host.messages().wanted == wanted {
        return;
    }
    // Rows of a query that only grew or shrank stay until the new ones arrive.
    let (before, now) = (host.messages().query.to_lowercase(), wanted.to_lowercase());
    if !now.starts_with(&before) && !before.starts_with(&now) {
        *host.messages() = Messages::default();
    }
    let machines: Vec<ServerKey> = (host.session().read(cx).connected_machines().iter())
        .map(|machine| machine.key)
        .collect();
    let messages = host.messages();
    messages.wanted.clone_from(&wanted);
    messages.asked = machines.len();
    messages.waiting = machines.len();
    messages.failures = 0;
    messages.settled = false;
    let delay = if machines.len() > 1 {
        DEBOUNCE_SEVERAL
    } else {
        DEBOUNCE
    };
    messages.tasks = machines
        .into_iter()
        .map(|machine| {
            let query = wanted.clone();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                let Ok(answer) = this.update(cx, |this: &mut H, cx| {
                    let input = json!({ "query": query });
                    let session = this.session().read(cx);
                    session.send_request(machine, "orchestration.searchThreads", input)
                }) else {
                    return;
                };
                let answer = answer.await;
                let _ = this.update(cx, |this, cx| found(this, answer, cx));
            })
        })
        .collect();
}

fn found<H: Host>(host: &mut H, answer: Result<Value, String>, cx: &mut Context<H>) {
    let interacted = host.interacted();
    let messages = host.messages();
    messages.waiting = messages.waiting.saturating_sub(1);
    let first = messages.query != messages.wanted;
    match answer {
        Ok(answer) => {
            if first {
                messages.query.clone_from(&messages.wanted);
                messages.hits.clear();
                messages.order.clear();
                messages.shown = 0;
                let settle = cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(SETTLE).await;
                    let _ = this.update(cx, |this: &mut H, _| this.messages().settled = true);
                });
                messages.tasks.push(settle);
            }
            let found = answer["matches"].as_array().into_iter().flatten();
            messages.hits.extend(found.filter_map(Hit::read));
        }
        Err(_) => messages.failures += 1,
    }
    let (query, hits) = (messages.query.clone(), messages.hits.clone());
    let ranked = ranked(host, &query, &hits, cx);
    let messages = host.messages();
    // `nextShownOrder`.
    if first || !(messages.settled || interacted) {
        messages.shown = ranked.len().min(H::LIMIT);
        messages.order = ranked;
    } else {
        let mut order: Vec<ThreadId> = (messages.order.iter().take(messages.shown))
            .filter(|thread| ranked.contains(thread))
            .cloned()
            .collect();
        let kept = order.len();
        let mut arrived = 0;
        for thread in ranked {
            if !order.contains(&thread) {
                arrived += usize::from(!messages.order.contains(&thread));
                order.push(thread);
            }
        }
        let room = H::LIMIT.max(kept + arrived.min(H::LATE_ROOM));
        messages.shown = order.len().min(H::LIMIT + H::LATE_ROOM).min(room);
        messages.order = order;
    }
    cx.notify();
}

fn ranked<H: Host>(host: &H, query: &str, hits: &[Hit], cx: &App) -> Vec<ThreadId> {
    let session = host.session().read(cx);
    let Some(query) = Query::new(query) else {
        return Vec::new();
    };
    let query = if H::PICKS {
        query
    } else {
        query.without_picks()
    };
    let several = session.has_several_machines();
    let threads = &session.shell.threads;
    let hits = hits.iter().filter_map(|hit| {
        let thread = threads
            .get(&hit.thread)
            .filter(|thread| host.takes(thread))?;
        let place = several.then(|| location(session, thread.server).1);
        Some((hit, thread, super::project_title(session, thread), place))
    });
    search::rank_messages(&query, hits, crate::time::now_ms())
}

impl Host for Palette {
    const LIMIT: usize = 10;
    const LATE_ROOM: usize = 3;
    const PICKS: bool = true;

    fn session(&self) -> &Entity<Session> {
        &self.session
    }

    fn messages(&mut self) -> &mut Messages {
        &mut self.messages
    }

    fn interacted(&self) -> bool {
        self.highlight.is_some()
    }

    fn takes(&self, thread: &ThreadShell) -> bool {
        super::searchable(thread)
    }
}

impl Palette {
    pub(super) fn search_messages(&mut self, cx: &mut Context<Self>) {
        let typed = self.query(cx);
        let searches = self.view == View::Root && !self.browsing(cx) && !typed.starts_with('>');
        look(self, if searches { &typed } else { "" }, cx);
    }

    /// The rows, those with the words written as typed first, and how many those are.
    pub(super) fn message_items(&self, session: &Session, now: i64) -> (Vec<Item>, usize) {
        let messages = &self.messages;
        if messages.order.is_empty() {
            return (Vec::new(), 0);
        }
        let mut items = self.thread_items(session, now);
        let current = messages.query == messages.wanted;
        let rows = messages.order.iter().take(messages.shown).filter_map(|id| {
            let hit = messages.hits.iter().find(|hit| hit.thread == *id)?;
            let place = items
                .iter()
                .position(|item| matches!(&item.act, Act::Thread(thread) if thread == id))?;
            let mut item = items.swap_remove(place);
            if let Detail::Thread { hint, .. } = &mut item.detail {
                *hint = Some(hit.hint(&messages.query));
            }
            if let Some(at) = &hit.at {
                item.timestamp = Some(crate::time::relative_ago(at, now));
            }
            item.secondary = false;
            let find = search::find_at(hit, &messages.query);
            item.act = Act::Message(hit.thread.clone(), find);
            Some((item, current && search::is_phrase(hit.quality)))
        });
        let (mut phrases, others): (Vec<_>, Vec<_>) = rows.partition(|(_, phrase)| *phrase);
        let count = phrases.len();
        phrases.extend(others);
        (phrases.into_iter().map(|(item, _)| item).collect(), count)
    }
}
