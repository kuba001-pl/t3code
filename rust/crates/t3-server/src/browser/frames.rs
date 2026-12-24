//! The frames of a page as the browser reports them: which document each shows, how far it has
//! loaded, and the script contexts it has.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use tokio::sync::OnceCell;

use super::connection::Session;

/// How far a document has come, in the order it gets there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lifecycle {
    Commit,
    DomContentLoaded,
    Load,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum World {
    /// The page's own scripts.
    Main,
    /// T3's, which the page cannot see or change.
    Utility,
}

#[derive(Clone)]
pub(super) struct ScriptContext {
    pub session: Session,
    pub id: i64,
    /// The object that holds the injected script, made on first use.
    pub helper: Arc<OnceCell<String>>,
}

impl ScriptContext {
    pub fn same(&self, other: &Self) -> bool {
        self.id == other.id && self.session.same(&other.session)
    }
}

/// A document on its way, with its id once the browser named it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingDocument {
    pub id: Option<String>,
    pub request: Option<String>,
}

pub(super) struct Frame {
    pub id: String,
    pub parent: Option<String>,
    pub children: Vec<String>,
    pub seq: u32,
    pub url: String,
    pub reached: HashSet<Lifecycle>,
    pub pending: Option<PendingDocument>,
    pub main: Option<ScriptContext>,
    pub utility: Option<ScriptContext>,
}

impl Frame {
    pub fn context(&self, world: World) -> Option<&ScriptContext> {
        match world {
            World::Main => self.main.as_ref(),
            World::Utility => self.utility.as_ref(),
        }
    }
}

/// One finished navigation, successful or not.
#[derive(Debug, Clone)]
pub(super) struct Navigation {
    pub order: u64,
    pub frame: String,
    pub url: String,
    /// `None` within the same document, else the new document's id.
    pub document: Option<Option<String>>,
    pub error: Option<String>,
}

const REMEMBERED: usize = 256;

/// The page's frame tree and what happened to it.
#[derive(Default)]
pub(super) struct Tree {
    pub frames: HashMap<String, Frame>,
    pub main: Option<String>,
    next_seq: u32,
    /// Counts navigations and requests for them, so a waiter can tell what came after it began.
    pub order: u64,
    pub navigations: VecDeque<Navigation>,
    /// Navigations the page asked for, by the order they were asked in.
    pub requested: VecDeque<(u64, String)>,
}

/// What a change of the tree means for the page's listeners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Change {
    Navigated(String),
    Detached(String),
}

impl Tree {
    fn seq(&mut self) -> u32 {
        self.next_seq += 1;
        self.next_seq - 1
    }

    pub fn main_frame(&self) -> Option<&Frame> {
        self.main.as_ref().and_then(|id| self.frames.get(id))
    }

    /// Every frame, parents before their children.
    pub fn in_order(&self) -> Vec<String> {
        let mut all = Vec::new();
        let mut next: Vec<String> = self.main.iter().cloned().collect();
        while let Some(id) = next.pop() {
            if let Some(frame) = self.frames.get(&id) {
                next.extend(frame.children.iter().rev().cloned());
                all.push(id);
            }
        }
        all
    }

    pub fn attach(&mut self, id: &str, parent: Option<&str>) {
        let parent = parent.filter(|parent| self.frames.contains_key(*parent));
        if self.frames.contains_key(id) {
            return;
        }
        if parent.is_none()
            && let Some(old) = self.main.take()
            && let Some(mut frame) = self.frames.remove(&old)
        {
            for child in &frame.children {
                if let Some(child) = self.frames.get_mut(child) {
                    child.parent = Some(id.to_owned());
                }
            }
            id.clone_into(&mut frame.id);
            self.frames.insert(id.to_owned(), frame);
            self.main = Some(id.to_owned());
            return;
        }
        let seq = self.seq();
        let frame = Frame {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            children: Vec::new(),
            seq,
            url: String::new(),
            reached: HashSet::from([Lifecycle::Commit]),
            pending: None,
            main: None,
            utility: None,
        };
        self.frames.insert(id.to_owned(), frame);
        match parent {
            Some(parent) => {
                if let Some(parent) = self.frames.get_mut(parent) {
                    parent.children.push(id.to_owned());
                }
            }
            None => self.main = Some(id.to_owned()),
        }
    }

    pub fn remove_children(&mut self, id: &str, changes: &mut Vec<Change>) {
        let children = self
            .frames
            .get(id)
            .map(|frame| frame.children.clone())
            .unwrap_or_default();
        for child in children {
            self.detach(&child, changes);
        }
    }

    pub fn detach(&mut self, id: &str, changes: &mut Vec<Change>) {
        if !self.frames.contains_key(id) {
            return;
        }
        self.remove_children(id, changes);
        if let Some(frame) = self.frames.remove(id) {
            if let Some(parent) = frame.parent.and_then(|id| self.frames.get_mut(&id)) {
                parent.children.retain(|child| child != id);
            }
            changes.push(Change::Detached(id.to_owned()));
        }
    }

    fn record(&mut self, navigation: Navigation) {
        if self.navigations.len() == REMEMBERED {
            self.navigations.pop_front();
        }
        self.navigations.push_back(navigation);
    }

    fn next_order(&mut self) -> u64 {
        self.order += 1;
        self.order
    }

    pub fn requested_navigation(&mut self, id: &str) {
        let order = self.next_order();
        if let Some(frame) = self.frames.get_mut(id) {
            frame.pending = Some(PendingDocument {
                id: None,
                request: None,
            });
            if self.requested.len() == REMEMBERED {
                self.requested.pop_front();
            }
            self.requested.push_back((order, id.to_owned()));
        }
    }

    /// A new document took the frame.
    pub fn committed(
        &mut self,
        id: &str,
        url: &str,
        document: &str,
        initial: bool,
        changes: &mut Vec<Change>,
    ) {
        self.remove_children(id, changes);
        let is_main = self.main.as_deref() == Some(id);
        let order = self.next_order();
        let Some(frame) = self.frames.get_mut(id) else {
            return;
        };
        let previous = std::mem::replace(&mut frame.url, url.to_owned());
        // A later navigation that is already on its way stays pending.
        frame.pending = frame
            .pending
            .take()
            .filter(|pending| pending.id.as_deref().is_some_and(|other| other != document));
        frame.reached = HashSet::from([Lifecycle::Commit]);
        let renewed = !initial && is_main && !previous.is_empty() && previous != "about:blank";
        self.record(Navigation {
            order,
            frame: id.to_owned(),
            url: url.to_owned(),
            document: Some(Some(document.to_owned())),
            error: None,
        });
        if !initial {
            changes.push(Change::Navigated(id.to_owned()));
        }
        if renewed {
            let seq = self.seq();
            if let Some(frame) = self.frames.get_mut(id) {
                frame.seq = seq;
            }
        }
    }

    pub fn moved_within_document(&mut self, id: &str, url: &str, changes: &mut Vec<Change>) {
        let order = self.next_order();
        let Some(frame) = self.frames.get_mut(id) else {
            return;
        };
        frame
            .pending
            .take_if(|pending| pending.id.is_none() && pending.request.is_none());
        url.clone_into(&mut frame.url);
        self.record(Navigation {
            order,
            frame: id.to_owned(),
            url: url.to_owned(),
            document: None,
            error: None,
        });
        changes.push(Change::Navigated(id.to_owned()));
    }

    /// The document on its way will not arrive.
    pub fn aborted(&mut self, id: &str, error: &str, document: Option<&str>) {
        let order = self.next_order();
        let Some(frame) = self.frames.get_mut(id) else {
            return;
        };
        let Some(pending) = frame.pending.take_if(|pending| {
            document.is_none_or(|document| pending.id.as_deref() == Some(document))
        }) else {
            return;
        };
        let url = frame.url.clone();
        self.record(Navigation {
            order,
            frame: id.to_owned(),
            url,
            document: Some(pending.id),
            error: Some(error.to_owned()),
        });
    }

    pub fn navigation_after(
        &self,
        order: u64,
        matches: impl Fn(&Navigation) -> bool,
    ) -> Option<Navigation> {
        self.navigations
            .iter()
            .find(|navigation| navigation.order > order && matches(navigation))
            .cloned()
    }
}
