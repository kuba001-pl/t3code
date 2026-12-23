//! Drafts kept across restarts (`composerDraftStore`'s persisted state): each thread's unsent
//! text, its context and its attachments, in the app's config directory.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{App, AppContext, Global, Task};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::attachments::{Attachment, Source};
use crate::credentials;
use crate::session::DraftHome;
use crate::session::picks::Picks;

const DEBOUNCE: Duration = Duration::from_millis(300);

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Stored {
    pub text: String,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub contexts: HashMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<StoredFile>,
    /// Set for a new thread's draft.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<DraftHome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picks: Option<Picks>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoredFile {
    id: String,
    image: bool,
    name: String,
    mime: String,
    size: u64,
    #[serde(default)]
    pasted_text: bool,
    path: PathBuf,
}

impl StoredFile {
    /// The attachment as it was, unless its file is gone.
    pub fn attachment(self) -> Option<Attachment> {
        if !self.path.is_file() {
            return None;
        }
        let mut attachment = Attachment::new(
            self.image,
            self.name,
            self.mime,
            self.size,
            Source::Path(self.path),
        );
        // Its references in the text name it by this id.
        attachment.id = self.id;
        attachment.pasted_text = self.pasted_text;
        Some(attachment)
    }

    pub fn context_id(&self) -> String {
        format!("{}_{}", if self.image { "image" } else { "file" }, self.id)
    }
}

/// A draft as its composer holds it.
pub(super) struct Draft<'a> {
    pub text: &'a str,
    pub contexts: &'a HashMap<String, Value>,
    pub reply: Option<&'a Value>,
    pub files: &'a [Attachment],
    pub home: Option<&'a DraftHome>,
    pub picks: Option<&'a Picks>,
}

impl Draft<'_> {
    fn is_empty(&self) -> bool {
        self.text.is_empty()
            && self.contexts.is_empty()
            && self.reply.is_none()
            && self.files.is_empty()
            // What was picked for a new thread goes when nothing was written for it.
            && (self.home.is_some() || self.picks.is_none())
    }

    fn is(&self, stored: &Stored) -> bool {
        stored.text == self.text
            && stored.contexts == *self.contexts
            && stored.reply.as_ref() == self.reply
            && stored.home.as_ref() == self.home
            && stored.picks.as_ref() == self.picks
            && stored.files.len() == self.files.len()
            && (stored.files.iter())
                .zip(self.files)
                .all(|(stored, file)| stored.id == file.id && stored.size == file.size)
    }
}

/// What the disk holds, or will after the next write.
#[derive(Default)]
pub(super) struct DraftStore {
    dir: Option<PathBuf>,
    drafts: BTreeMap<String, Stored>,
    /// Attachment bytes no file holds yet.
    blobs: HashMap<PathBuf, Arc<[u8]>>,
    dirty: bool,
    writer: Option<Task<()>>,
}

impl Global for DraftStore {}

fn index(dir: &Path) -> PathBuf {
    dir.join("drafts.json")
}

fn files(dir: &Path) -> PathBuf {
    dir.join("draft-files")
}

struct Write {
    dir: PathBuf,
    index: Vec<u8>,
    blobs: HashMap<PathBuf, Arc<[u8]>>,
    kept: HashSet<PathBuf>,
}

impl Write {
    fn run(self) {
        for (path, bytes) in self.blobs {
            let _ = credentials::write_private(&path, &bytes);
        }
        if credentials::write_private(&index(&self.dir), &self.index).is_err() {
            return;
        }
        let stored = std::fs::read_dir(files(&self.dir)).into_iter().flatten();
        for path in stored.flatten().map(|entry| entry.path()) {
            if !self.kept.contains(&path) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

impl DraftStore {
    fn read(dir: Option<PathBuf>) -> Self {
        let drafts = dir
            .as_deref()
            .and_then(|dir| std::fs::read(index(dir)).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            dir,
            drafts,
            ..Self::default()
        }
    }

    /// The drafts of the last run; later ones are written as they change.
    pub fn open(cx: &mut App) -> BTreeMap<String, Stored> {
        let store = Self::read(credentials::config_dir());
        let drafts = store.drafts.clone();
        cx.set_global(store);
        cx.on_app_quit(|cx| {
            if let Some(write) = cx.global_mut::<Self>().take_write() {
                write.run();
            }
            async {}
        })
        .detach();
        drafts
    }

    /// Notes the draft of `key` as it is now; an empty one goes.
    pub fn note(key: &str, draft: &Draft, cx: &mut App) {
        let stored = cx.global::<Self>().drafts.get(key);
        let same = stored.map_or(draft.is_empty(), |stored| draft.is(stored));
        if !same {
            cx.global_mut::<Self>().set(key, draft);
            Self::schedule(cx);
        }
    }

    /// `composerDraftHasUserContent`.
    pub fn written(key: &str, cx: &App) -> bool {
        cx.try_global::<Self>()
            .and_then(|store| store.drafts.get(key))
            .is_some_and(|draft| {
                !draft.text.trim().is_empty()
                    || !draft.contexts.is_empty()
                    || !draft.files.is_empty()
                    || draft.reply.is_some()
            })
    }

    pub fn take(key: &str, cx: &mut App) -> Option<Stored> {
        let taken = cx.global_mut::<Self>().drafts.remove(key)?;
        Self::schedule(cx);
        Some(taken)
    }

    pub fn put(key: &str, draft: Stored, cx: &mut App) {
        let store = cx.global_mut::<Self>();
        store.drafts.insert(key.to_owned(), draft);
        Self::schedule(cx);
    }

    fn set(&mut self, key: &str, draft: &Draft) {
        if draft.is_empty() {
            self.drafts.remove(key);
            return;
        }
        let Some(dir) = self.dir.as_deref().map(files) else {
            return;
        };
        let files = draft.files.iter().map(|file| StoredFile {
            id: file.id.clone(),
            image: file.image,
            name: file.name.clone(),
            mime: file.mime.clone(),
            size: file.size,
            pasted_text: file.pasted_text,
            path: match &file.source {
                Source::Path(path) => path.clone(),
                Source::Bytes(bytes) => {
                    let path = dir.join(&file.id);
                    self.blobs.insert(path.clone(), bytes.clone());
                    path
                }
            },
        });
        let stored = Stored {
            text: draft.text.to_owned(),
            contexts: draft.contexts.clone(),
            reply: draft.reply.cloned(),
            files: files.collect(),
            home: draft.home.cloned(),
            picks: draft.picks.cloned(),
        };
        self.drafts.insert(key.to_owned(), stored);
    }

    fn take_write(&mut self) -> Option<Write> {
        let dir = self.dir.clone().filter(|_| self.dirty)?;
        self.dirty = false;
        let kept: HashSet<PathBuf> = (self.drafts.values())
            .flat_map(|draft| &draft.files)
            .map(|file| file.path.clone())
            .collect();
        let mut blobs = std::mem::take(&mut self.blobs);
        blobs.retain(|path, _| kept.contains(path));
        Some(Write {
            index: serde_json::to_vec(&self.drafts).ok()?,
            dir,
            blobs,
            kept,
        })
    }

    fn schedule(cx: &mut App) {
        let store = cx.global_mut::<Self>();
        store.dirty = true;
        if store.writer.is_some() {
            return;
        }
        let writer = cx.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(DEBOUNCE).await;
                let write = cx.update(|cx| {
                    let store = cx.global_mut::<Self>();
                    let write = store.take_write();
                    if write.is_none() {
                        store.writer = None;
                    }
                    write
                });
                let Some(write) = write else { break };
                cx.background_spawn(async move { write.run() }).await;
            }
        });
        cx.global_mut::<Self>().writer = Some(writer);
    }
}

/// The text without the references of files that are gone.
pub(super) fn without_missing(text: String, gone: &[String]) -> String {
    gone.iter().fold(text, |text, context| {
        crate::chips::without_reference(&text, context)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_and_its_pasted_image_come_back() {
        let dir = std::env::temp_dir().join(format!("t3-drafts-{}", uuid::Uuid::new_v4()));
        let mut store = DraftStore::read(Some(dir.clone()));
        let image = Attachment::new(
            true,
            "shot.png".into(),
            "image/png".into(),
            3,
            Source::Bytes(vec![1, 2, 3].into()),
        );
        let contexts = HashMap::new();
        let mut draft = Draft {
            text: "look",
            contexts: &contexts,
            reply: None,
            files: std::slice::from_ref(&image),
            home: None,
            picks: None,
        };
        store.set("thread", &draft);
        store.dirty = true;
        store.take_write().expect("a change to write").run();

        let mut again = DraftStore::read(Some(dir.clone()));
        let stored = again.drafts["thread"].clone();
        assert!(draft.is(&stored));
        let path = stored.files[0].path.clone();
        assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3]);
        let back = stored.files[0].clone().attachment().unwrap();
        assert_eq!(back.context_id(), image.context_id());

        // Sent: the entry and its bytes both go.
        draft.text = "";
        draft.files = &[];
        again.set("thread", &draft);
        again.dirty = true;
        again.take_write().expect("a change to write").run();
        assert!(!path.exists());
        assert!(DraftStore::read(Some(dir.clone())).drafts.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
