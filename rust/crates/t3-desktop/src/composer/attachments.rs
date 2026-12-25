//! The composer's attachments (`useComposerAttachmentIntake.ts`, `ComposerAttachmentStrip.tsx`,
//! `ComposerAttachButton`) and the prompt each thread keeps while another one is open.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, ClipboardEntry, Context, InteractiveElement, IntoElement,
    ObjectFit, ParentElement, PathPromptOptions, StatefulInteractiveElement, Styled, StyledImage,
    Task, Window, deferred, div, img,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::{ProjectId, RuntimeMode, ThreadId};

use super::Composer;
use super::draft_store::{Draft, DraftStore, Stored, StoredFile, without_missing};
use crate::attachment_view::AttachFile;
use crate::attachments::{self, Attachment, Kind, Source, Upload};
use crate::bridge::{self, Pump};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{DraftHome, Outgoing, Selection, Session, picks};
use crate::theme::{Theme, radius};
use crate::toast::{self, Toast};
use crate::ui::{Tipped, icon, theme};

/// `PASTED_TEXT_ATTACHMENT_THRESHOLD_BYTES` and `PROVIDER_SEND_TURN_MAX_INPUT_CHARS`.
const PASTE_THRESHOLD: usize = 32 * 1024;
const MAX_INPUT_CHARS: usize = 120_000;

/// A draft's own prompt, kept while another thread is in the composer.
#[derive(Default)]
pub struct SavedDraft {
    pub(super) text: String,
    terminal_contexts: HashMap<String, Value>,
    reply: Option<Value>,
    /// How many files of it wait in its composer.
    attached: usize,
    /// Set for a new thread's draft, which the sidebar lists.
    home: Option<DraftHome>,
    /// Those of the last run, until a composer shows the draft.
    unread: Vec<StoredFile>,
    /// What the disk held of a discarded draft, for undo.
    stored: Option<Stored>,
}

/// The thread or draft the composer is writing to. A draft's key is the thread it becomes.
#[derive(Clone, PartialEq)]
struct Surface {
    key: ThreadId,
    home: Option<DraftHome>,
}

/// An unsent new thread as the sidebar lists it (`SidebarDraftRow`).
#[derive(Clone, PartialEq)]
pub struct DraftRow {
    pub id: ThreadId,
    pub home: DraftHome,
    pub preview: String,
}

struct Running {
    _pump: Pump,
    _task: Task<()>,
    minted: Arc<OnceLock<String>>,
}

#[derive(Default)]
pub(super) struct Attachments {
    /// Attachments by the draft or question they were added to.
    lists: HashMap<String, Vec<Attachment>>,
    uploads: HashMap<String, Running>,
    /// Files whose reference was deleted from the text; undo brings the reference and them back.
    parked: Vec<Attachment>,
    surface: Option<Surface>,
    /// Enter was pressed before everything was uploaded: the message goes once it is.
    pub held: bool,
    /// How it was sent.
    pub held_as: super::Intent,
    menu: bool,
    offline: bool,
}

/// Removing an image the text refers to asks first (`removeComposerImage`).
pub struct ConfirmRemoveImage {
    pub composer: gpui_kit::Entity<Composer>,
    pub id: String,
    pub name: String,
}

impl gpui_kit::EventEmitter<ConfirmRemoveImage> for Session {}

/// A file on its way into a draft.
struct Incoming {
    name: String,
    mime: String,
    size: u64,
    source: Source,
    folder: bool,
    pasted_text: bool,
}

impl Incoming {
    fn bytes(name: &str, mime: &str, bytes: Vec<u8>) -> Self {
        Self {
            name: name.into(),
            mime: mime.into(),
            size: bytes.len() as u64,
            source: Source::Bytes(bytes.into()),
            folder: false,
            pasted_text: false,
        }
    }

    fn path(path: PathBuf) -> Self {
        let metadata = std::fs::metadata(&path).ok();
        let name = path.file_name().map_or_else(
            || path.to_string_lossy().into_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        Self {
            mime: attachments::mime_for_name(&name),
            name,
            size: metadata.as_ref().map_or(0, std::fs::Metadata::len),
            folder: metadata.is_some_and(|metadata| metadata.is_dir()),
            source: Source::Path(path),
            pasted_text: false,
        }
    }
}

/// The text put away for each thread and draft, shared by the composers of one window.
#[derive(Default)]
pub struct SavedDrafts {
    drafts: HashMap<String, SavedDraft>,
    /// Discarded from the sidebar: their files go once a composer next shows the thread.
    discarded: HashSet<String>,
    /// The open draft's row, as it was when the draft was opened, so it stays put while typing.
    open: Option<DraftRow>,
}

impl gpui_kit::Global for SavedDrafts {}

fn saved(cx: &mut App) -> &mut SavedDrafts {
    if cx.try_global::<SavedDrafts>().is_none() {
        let stored = DraftStore::open(cx);
        for (key, picks) in stored
            .iter()
            .filter_map(|(key, d)| Some((key, d.picks.clone()?)))
        {
            picks::edit(key, cx, |held| *held = picks);
        }
        let drafts = stored.into_iter().map(|(key, stored)| {
            let draft = SavedDraft {
                attached: stored.files.len(),
                home: stored.home,
                text: stored.text,
                terminal_contexts: stored.contexts,
                reply: stored.reply,
                unread: stored.files,
                stored: None,
            };
            (key, draft)
        });
        let saved = SavedDrafts {
            drafts: drafts.collect(),
            ..SavedDrafts::default()
        };
        cx.set_global(saved);
    }
    cx.global_mut::<SavedDrafts>()
}

fn saved_drafts(cx: &mut App) -> &mut HashMap<String, SavedDraft> {
    &mut saved(cx).drafts
}

impl SavedDrafts {
    /// `composerDraftHasUserContent`, for a thread the composer is not on.
    pub fn has(thread: &str, cx: &App) -> bool {
        cx.try_global::<Self>()
            .and_then(|saved| saved.drafts.get(thread))
            .is_some_and(SavedDraft::written)
    }

    /// `useSidebarDrafts`: the unsent new threads, newest first.
    pub fn rows(cx: &App) -> Vec<DraftRow> {
        let Some(saved) = cx.try_global::<Self>() else {
            return Vec::new();
        };
        let mut rows: Vec<DraftRow> = (saved.drafts.iter())
            .filter_map(|(id, draft)| draft.row(id))
            .chain(saved.open.clone())
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.home.created_at));
        rows
    }

    pub fn discard(thread: &str, cx: &mut App) -> Option<SavedDraft> {
        let saved = saved(cx);
        saved.open.take_if(|open| open.id == thread);
        let mut draft = saved.drafts.remove(thread).filter(SavedDraft::written)?;
        saved.discarded.insert(thread.to_owned());
        draft.stored = DraftStore::take(thread, cx);
        Some(draft)
    }

    /// Drops the drafts of a removed machine's threads and projects.
    pub fn forget(threads: &HashSet<ThreadId>, projects: &HashSet<ProjectId>, cx: &mut App) {
        let gone = |id: &str, draft: &SavedDraft| {
            let home = draft.home.as_ref();
            threads.contains(id) || home.is_some_and(|home| projects.contains(&home.project))
        };
        let removed: Vec<String> = saved_drafts(cx)
            .extract_if(|id, draft| gone(id, draft))
            .map(|(id, _)| id)
            .collect();
        for id in removed {
            DraftStore::take(&id, cx);
            picks::forget(&id, cx);
        }
    }

    /// Takes a discard back, unless the thread has a new draft by now.
    pub fn restore(thread: &str, mut draft: SavedDraft, cx: &mut App) -> bool {
        let stored = draft.stored.take();
        let saved = saved(cx);
        if saved.drafts.get(thread).is_some_and(SavedDraft::written)
            || !saved.discarded.remove(thread)
        {
            return false;
        }
        saved.drafts.insert(thread.to_owned(), draft);
        if let Some(stored) = stored {
            DraftStore::put(thread, stored, cx);
        }
        true
    }
}

impl SavedDraft {
    /// `composerDraftHasUserContent`.
    fn written(&self) -> bool {
        self.attached > 0
            || !self.text.trim().is_empty()
            || !self.terminal_contexts.is_empty()
            || self.reply.is_some()
    }

    fn row(&self, id: &str) -> Option<DraftRow> {
        let home = self.home.clone().filter(|_| self.written())?;
        let text = crate::chips::plain_text(&self.text, true);
        let preview = match text.trim().lines().next() {
            Some(line) => line.to_owned(),
            None => {
                let count = self.attached + self.terminal_contexts.len();
                tr!("{count} attachments", count)
            }
        };
        Some(DraftRow {
            id: id.to_owned(),
            home,
            preview,
        })
    }
}

/// Whether the draft of `id` holds anything, open or not.
pub fn draft_written(id: &str, cx: &App) -> bool {
    DraftStore::written(id, cx)
}

/// Whether the draft of `id` holds attachments, which stay on the machine they were added on.
pub fn has_attachments(id: &str, cx: &App) -> bool {
    DraftStore::holds_files(id, cx)
}

pub fn names_threads(id: &str, cx: &App) -> bool {
    DraftStore::names_threads(id, cx)
}

/// The text of a draft that is not on screen; `None` when its thread is gone.
pub(super) fn stored_text(key: &str, cx: &mut App) -> Option<String> {
    let session = &cx.global::<crate::session::SessionHandle>().0;
    let lives = session.read(cx).shell.threads.contains_key(key);
    match saved_drafts(cx).get(key) {
        Some(draft) => Some(draft.text.clone()),
        None => lives.then(String::new),
    }
}

/// Replaces that text. `composer` knows the draft's files.
pub(super) fn store_text(key: &str, text: String, composer: Option<&Composer>, cx: &mut App) {
    if stored_text(key, cx).is_none() {
        return;
    }
    saved_drafts(cx).entry(key.to_owned()).or_default().text = text;
    match composer {
        Some(composer) => composer.note_away(key, cx),
        None => note_saved(key, &[], cx),
    }
}

/// Drops what an ended edit left behind.
pub(super) fn forget_draft(key: &str, cx: &mut App) {
    saved_drafts(cx).remove(key);
}

/// [`Composer::note`] for a draft that is put away.
fn note_saved(key: &str, files: &[Attachment], cx: &mut App) {
    let Some(saved) = saved_drafts(cx).get(key) else {
        return;
    };
    let (text, contexts, reply, home, unread) = (
        saved.text.clone(),
        saved.terminal_contexts.clone(),
        saved.reply.clone(),
        saved.home.clone(),
        saved.unread.clone(),
    );
    let picks = picks::of(key, cx).cloned();
    if !unread.is_empty() {
        let stored = Stored {
            text,
            contexts,
            reply,
            files: unread,
            home,
            picks,
            stashed: None,
        };
        DraftStore::put(key, stored, cx);
        return;
    }
    let draft = Draft {
        text: &text,
        contexts: &contexts,
        reply: reply.as_ref(),
        files,
        home: home.as_ref(),
        picks: picks.as_ref(),
    };
    DraftStore::note(key, &draft, cx);
}

fn surface(session: &Session, editing: Option<&super::queued::Editing>) -> Option<Surface> {
    if let Some(editing) = editing {
        return Some(Surface {
            key: editing.key(),
            home: None,
        });
    }
    Some(Surface {
        key: session.surface_thread_id()?,
        home: session.open_draft_home().map(|(_, home)| home),
    })
}

impl Composer {
    /// Each thread and draft has its own prompt and attachments: puts the old ones away and
    /// brings the new ones back.
    pub(super) fn switch_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        saved(cx);
        let next = surface(self.session.read(cx), self.editing.as_ref());
        let previous = std::mem::replace(&mut self.attachments.surface, next.clone());
        if previous == next {
            return;
        }
        let home = |surface: &Option<Surface>| surface.as_ref().is_some_and(|s| s.home.is_some());
        let drafts = home(&previous) || home(&next);
        // The draft became its thread.
        if let (Some(previous), Some(next)) = (&previous, &next)
            && previous.key == next.key
        {
            saved(cx).open = None;
            self.note_draft(cx);
            return;
        }
        self.attachments.held = false;
        self.attachments.menu = false;
        self.save_draft(previous, cx);
        if let Some(next) = &next
            && saved(cx).discarded.remove(&next.key)
        {
            for file in self.attachments.lists.remove(&next.key).unwrap_or_default() {
                self.discard(&file, cx);
            }
        }
        let saved = next
            .as_ref()
            .and_then(|next| saved_drafts(cx).remove(&next.key))
            .unwrap_or_default();
        if drafts {
            let row = next.as_ref().and_then(|next| saved.row(&next.key));
            cx.global_mut::<SavedDrafts>().open = row;
        }
        self.terminal_contexts = saved.terminal_contexts;
        self.reply = saved.reply;
        let mut gone = Vec::new();
        let (mut images, mut files) = (Vec::new(), Vec::new());
        for file in saved.unread {
            let context = file.context_id();
            match DraftStore::attachment(&file, cx) {
                Some(file) if file.image => images.push(file),
                Some(file) => files.push(file),
                None => gone.push(context),
            }
        }
        if let Some(next) = next {
            let ids: Vec<String> = files.iter().map(|file| file.id.clone()).collect();
            let list = self.attachments.lists.entry(next.key.clone()).or_default();
            list.extend(files);
            self.set_text(&without_missing(saved.text, &gone), window, cx);
            for id in ids {
                self.start_upload(&id, window, cx);
            }
            if !images.is_empty() {
                self.prepare(next.key, images, false, window, cx);
            }
        } else {
            self.set_text("", window, cx);
        }
    }

    /// A draft for the composer to open, with files that are uploaded already.
    pub(super) fn put_draft(
        &mut self,
        key: &str,
        message: &Outgoing,
        terminal_contexts: HashMap<String, Value>,
        cx: &mut App,
    ) {
        let draft = SavedDraft {
            attached: message.attachments.len(),
            text: message.text.clone(),
            terminal_contexts,
            reply: message.reply.clone(),
            ..SavedDraft::default()
        };
        saved_drafts(cx).insert(key.to_owned(), draft);
        self.attachments
            .lists
            .insert(key.to_owned(), message.attachments.clone());
    }

    pub(super) fn drop_files(&mut self, key: &str) -> Vec<Attachment> {
        self.attachments.lists.remove(key).unwrap_or_default()
    }

    /// The draft of `surface` as the composer holds it, for the disk.
    fn note(&self, surface: &Surface, cx: &mut App) {
        if super::queued::is_queued_key(&surface.key) {
            return;
        }
        let picks = picks::of(&surface.key, cx).cloned();
        let text = match self.question_request {
            Some(_) => self.stashed_prompt.clone().unwrap_or_default().into(),
            None => self.input.read(cx).value(),
        };
        let draft = Draft {
            text: &text,
            contexts: &self.terminal_contexts,
            reply: self.reply.as_ref(),
            files: (self.attachments.lists.get(&surface.key)).map_or(&[], Vec::as_slice),
            home: surface.home.as_ref(),
            picks: picks.as_ref(),
        };
        DraftStore::note(&surface.key, &draft, cx);
    }

    pub(super) fn note_draft(&self, cx: &mut App) {
        if let Some(surface) = &self.attachments.surface {
            self.note(surface, cx);
        }
    }

    fn note_away(&self, key: &str, cx: &mut App) {
        let files = self.attachments.lists.get(key);
        note_saved(key, files.map_or(&[], Vec::as_slice), cx);
    }

    fn save_draft(&mut self, surface: Option<Surface>, cx: &mut App) {
        if let Some(surface) = &surface {
            self.note(surface, cx);
        }
        let text = if self.question_request.take().is_some() {
            self.drafts.clear();
            self.question_index = 0;
            self.stashed_prompt.take().unwrap_or_default()
        } else {
            self.input.read(cx).value().to_string()
        };
        let terminal_contexts = std::mem::take(&mut self.terminal_contexts);
        let reply = self.reply.take();
        if let Some(surface) = surface {
            let draft = SavedDraft {
                attached: (self.attachments.lists.get(&surface.key)).map_or(0, Vec::len),
                text,
                terminal_contexts,
                reply,
                home: surface.home,
                ..SavedDraft::default()
            };
            // An emptied new thread stays too: its text returns here when its send fails.
            if draft.home.is_some() || draft.written() {
                saved_drafts(cx).insert(surface.key, draft);
            }
        }
    }

    /// Lists the open draft with what it holds now: it opened with this text.
    pub(super) fn list_open_draft(&self, cx: &mut App) {
        let Some(surface) = (self.attachments.surface.as_ref()).filter(|s| s.home.is_some()) else {
            return;
        };
        let draft = SavedDraft {
            attached: (self.attachments.lists.get(&surface.key)).map_or(0, Vec::len),
            text: self.input.read(cx).value().to_string(),
            home: surface.home.clone(),
            ..SavedDraft::default()
        };
        saved(cx).open = draft.row(&surface.key);
    }

    /// A composer that closes leaves its text for the next one on the same thread.
    pub(super) fn keep_draft(&mut self, cx: &mut App) {
        let surface = self.attachments.surface.take();
        self.save_draft(surface, cx);
    }

    fn draft_key(&self) -> Option<String> {
        Some(self.attachments.surface.as_ref()?.key.clone())
    }

    /// Where a new attachment goes: the shown question's answer, else the draft.
    pub(super) fn attachment_key(&self, cx: &App) -> Option<String> {
        match self.active_question(cx) {
            Some((request, questions, index)) => {
                Some(format!("question:{request}:{}", questions[index].id))
            }
            None => self.draft_key(),
        }
    }

    pub(super) fn attached(&self, cx: &App) -> &[Attachment] {
        self.attachment_key(cx)
            .and_then(|key| self.attachments.lists.get(&key))
            .map_or(&[], Vec::as_slice)
    }

    fn attachment_mut(&mut self, id: &str) -> Option<&mut Attachment> {
        self.attachments
            .lists
            .values_mut()
            .flatten()
            .chain(&mut self.attachments.parked)
            .find(|attachment| attachment.id == id)
    }

    /// `fileAttachmentStagingLimit`: the largest file the server takes, or `None` for no files.
    fn file_limit(&self, cx: &App) -> Option<u64> {
        let Some(capabilities) = &self.session.read(cx).capabilities else {
            return Some(attachments::MAX_FILE_BYTES);
        };
        if capabilities.extra.get("attachmentUploads") != Some(&Value::Bool(true)) {
            return None;
        }
        let limit = capabilities
            .extra
            .get("fileAttachments")?
            .get("maxUploadBytes")?
            .as_u64()?;
        Some(limit.min(attachments::MAX_FILE_BYTES))
    }

    /// Whether the shown question takes attachments; no question always does.
    fn question_takes_files(&self, cx: &App) -> bool {
        let Some((request, questions, index)) = self.active_question(cx) else {
            return true;
        };
        let session = self.session.read(cx);
        session
            .capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.extra.get("questionAttachments"))
            == Some(&Value::Bool(true))
            && questions[index].extra.get("allowCustomAnswer") != Some(&Value::Bool(false))
            && !session.responding.contains(&request)
    }

    /// Takes picked, dropped or pasted files.
    pub fn attach_paths(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let read = cx.background_spawn(async move {
            paths
                .into_iter()
                .map(Incoming::path)
                .collect::<Vec<Incoming>>()
        });
        let key = self.attachment_key(cx);
        cx.spawn_in(window, async move |this, cx| {
            let files = read.await;
            let _ = this.update_in(cx, |this, window, cx| this.stage(key, files, window, cx));
        })
        .detach();
    }

    /// "Add to chat" in a sent file's preview.
    pub fn attach_bytes(&mut self, file: &AttachFile, window: &mut Window, cx: &mut Context<Self>) {
        let incoming = Incoming::bytes(&file.name, &file.mime, file.bytes.to_vec());
        self.stage(self.attachment_key(cx), vec![incoming], window, cx);
    }

    /// `stageComposerAttachments`.
    fn stage(
        &mut self,
        key: Option<String>,
        files: Vec<Incoming>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = key.filter(|_| !files.is_empty()) else {
            return;
        };
        if !self.question_takes_files(cx) {
            toast::show(
                Toast::new(
                    toast::Kind::Error,
                    t("This question cannot accept attachments."),
                ),
                cx,
            );
            return;
        }
        let limit = self.file_limit(cx);
        let local = self.session.read(cx).is_local();
        let by_path = local && self.full_access(cx);
        let mut count = self.attachments.lists.get(&key).map_or(0, Vec::len);
        let mut error = None;
        let mut links = Vec::new();
        let mut added = Vec::new();
        let mut images = Vec::new();
        for file in files {
            let path = match &file.source {
                Source::Path(path) => Some(path.to_string_lossy().into_owned()),
                Source::Bytes(_) => None,
            };
            if file.folder {
                match path.filter(|_| local) {
                    Some(path) => links.push(path),
                    None => error = Some(t(FOLDER_REMOTE).to_owned()),
                }
                continue;
            }
            let kind = attachments::classify(&file.name, &file.mime);
            if kind == Kind::Image && file.size == 0 {
                error = Some(attachments::unreadable_image(&file.name));
                continue;
            }
            let refused = match (kind, limit) {
                (Kind::File, None) => {
                    Some(t("This server does not support file attachments.").to_owned())
                }
                (Kind::File, Some(limit)) if file.size > limit => {
                    Some(attachments::too_large(&file.name, limit))
                }
                (Kind::UnsupportedImage, _) => Some(tr!(
                    "'{name}' is not a supported image type. Attach GIF, HEIC, HEIF, JPEG, PNG, or WebP images.",
                    name = file.name
                )),
                (Kind::Image, _) if file.size > attachments::MAX_SOURCE_IMAGE_BYTES => {
                    Some(attachments::incompressible(&file.name))
                }
                _ => None,
            };
            if let Some(refused) = refused {
                match path.filter(|_| by_path && file.size > 0) {
                    Some(path) => links.push(path),
                    None => error = Some(refused),
                }
                continue;
            }
            if count >= attachments::MAX_ATTACHMENTS {
                error = Some(tr!(
                    "You can attach up to {max} files per message.",
                    max = attachments::MAX_ATTACHMENTS
                ));
                continue;
            }
            if file.size == 0 {
                error = Some(tr!(
                    "'{name}' is empty or could not be read.",
                    name = file.name
                ));
                continue;
            }
            count += 1;
            let mut attachment = Attachment::new(
                kind == Kind::Image,
                file.name,
                file.mime,
                file.size,
                file.source,
            );
            attachment.pasted_text = file.pasted_text;
            if kind == Kind::Image {
                images.push(attachment);
            } else {
                added.push(attachment);
            }
        }
        self.session.update(cx, |session, cx| {
            session.notice = error.map(Into::into);
            cx.notify();
        });
        // `imageAttachmentsGetChips`: an image is named in the text once there is text.
        let chips = key.starts_with("question:")
            || !crate::chips::without_references(&self.input.read(cx).value())
                .trim()
                .is_empty();
        let mut insert: Vec<String> = added.iter().map(Attachment::reference).collect();
        insert.extend(links.iter().map(|path| crate::mentions::file_link(path)));
        let files: Vec<String> = added.iter().map(|file| file.id.clone()).collect();
        self.attachments
            .lists
            .entry(key.clone())
            .or_default()
            .extend(added);
        self.insert_references(&key, &insert, window, cx);
        for id in files {
            self.start_upload(&id, window, cx);
        }
        if !images.is_empty() {
            self.prepare(key, images, chips, window, cx);
        }
        cx.notify();
    }

    /// Compresses images one after another; each shows its tile from the start.
    fn prepare(
        &mut self,
        key: String,
        images: Vec<Attachment>,
        chips: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let resize = crate::settings::store::client_value("resizeImageAttachments", cx)
            .as_bool()
            .unwrap_or(true);
        self.attachments
            .lists
            .entry(key.clone())
            .or_default()
            .extend(images.iter().cloned());
        cx.spawn_in(window, async move |this, cx| {
            for image in images {
                let id = image.id.clone();
                let gone = this.update(cx, |this, _| this.attachment_mut(&id).is_none());
                if gone.unwrap_or(true) {
                    continue;
                }
                let prepared = cx
                    .background_spawn(async move {
                        let bytes = match image.source {
                            Source::Bytes(bytes) => bytes,
                            Source::Path(path) => std::fs::read(path)
                                .map_err(|_| attachments::unreadable_image(&image.name))?
                                .into(),
                        };
                        attachments::prepare_image(&image.name, &image.mime, bytes, resize)
                    })
                    .await;
                let _ = this.update_in(cx, |this, window, cx| {
                    this.prepared(&key, &id, prepared, chips, window, cx);
                });
            }
        })
        .detach();
    }

    /// Images of a stashed prompt, back in the open draft.
    pub(super) fn prepare_restored(
        &mut self,
        images: Vec<Attachment>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(key) = self.draft_key().filter(|_| !images.is_empty()) {
            self.prepare(key, images, false, window, cx);
        }
    }

    fn prepared(
        &mut self,
        key: &str,
        id: &str,
        prepared: Result<attachments::Prepared, String>,
        chips: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = match self.attachments.lists.get(key) {
            Some(list) if list.iter().any(|image| image.id == id) => key.to_owned(),
            // The draft became a thread while the image was being compressed.
            _ => match self
                .attachments
                .lists
                .iter()
                .find(|(_, list)| list.iter().any(|image| image.id == id))
            {
                Some((key, _)) => key.clone(),
                None => return,
            },
        };
        let list = self.attachments.lists.entry(key.clone()).or_default();
        let result = prepared.map(|prepared| {
            // A byte-for-byte repeat of an image the draft has is dropped.
            let repeat = list.iter().any(|image| {
                image.image
                    && image.id != id
                    && image.name == prepared.name
                    && matches!(&image.source, Source::Bytes(bytes) if *bytes == prepared.bytes)
                    && image.upload != Upload::Preparing
            });
            (!repeat).then_some(prepared)
        });
        match result {
            Ok(Some(prepared)) => {
                let Some(image) = list.iter_mut().find(|image| image.id == id) else {
                    return;
                };
                image.name = prepared.name;
                image.mime = prepared.mime;
                image.size = prepared.bytes.len() as u64;
                image.source = Source::Bytes(prepared.bytes);
                image.thumbnail = Some(prepared.thumbnail);
                let reference = image.reference();
                if chips {
                    self.insert_references(&key, &[reference], window, cx);
                }
                self.start_upload(id, window, cx);
            }
            Ok(None) => {
                list.retain(|image| image.id != id);
                self.send_held(window, cx);
            }
            Err(message) => {
                list.retain(|image| image.id != id);
                self.attachments.held = false;
                self.session.update(cx, |session, cx| {
                    session.notice = Some(message.into());
                    cx.notify();
                });
            }
        }
        cx.notify();
    }

    /// `insertAttachmentReferences`: at the caret, or at the end of a draft that is not shown.
    fn insert_references(
        &mut self,
        key: &str,
        references: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if references.is_empty() {
            return;
        }
        let text = format!("{} ", references.join(" "));
        if self.attachment_key(cx).as_deref() != Some(key) {
            let saved = &mut saved_drafts(cx).entry(key.to_owned()).or_default().text;
            if saved
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace())
            {
                saved.push(' ');
            }
            saved.push_str(&text);
            self.note_away(key, cx);
            return;
        }
        self.insert_reference(&text, window, cx);
    }

    fn start_upload(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let access = session
            .can_send()
            .then(|| session.client().cloned())
            .flatten()
            .zip(session.media().map(|(base, _)| base.clone()));
        let Some(attachment) = self.attachment_mut(id) else {
            return;
        };
        let Some((client, base)) = access else {
            attachment.upload = Upload::Failed(t("Not connected").into());
            self.attachments.held = false;
            cx.notify();
            return;
        };
        attachment.upload = Upload::Sending(0);
        let (tx, mut rx) = tokio::sync::watch::channel(Upload::Sending(0));
        let minted = Arc::new(OnceLock::new());
        let pump = bridge::spawn_task(attachments::upload(
            client,
            base,
            attachment.clone(),
            tx,
            minted.clone(),
        ));
        let watched = id.to_owned();
        let task = cx.spawn_in(window, async move |this, cx| {
            while rx.changed().await.is_ok() {
                let state = rx.borrow_and_update().clone();
                let done = !matches!(state, Upload::Sending(_));
                let moved = this.update_in(cx, |this, window, cx| {
                    let failed = matches!(state, Upload::Failed(_));
                    if let Some(attachment) = this.attachment_mut(&watched) {
                        attachment.upload = state;
                    }
                    if done {
                        this.attachments.uploads.remove(&watched);
                    }
                    this.chips_settle = true;
                    this.input.update(cx, |_, cx| cx.notify());
                    if failed {
                        this.attachments.held = false;
                    }
                    this.send_held(window, cx);
                    cx.notify();
                });
                if done || moved.is_err() {
                    break;
                }
            }
        });
        self.attachments.uploads.insert(
            id.to_owned(),
            Running {
                _pump: pump,
                _task: task,
                minted,
            },
        );
        cx.notify();
    }

    fn retry_failed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let failed: Vec<String> = self
            .attachments
            .lists
            .values()
            .flatten()
            .filter(|attachment| matches!(attachment.upload, Upload::Failed(_)))
            .map(|attachment| attachment.id.clone())
            .collect();
        for id in failed {
            self.start_upload(&id, window, cx);
        }
    }

    /// Uploads that failed while the connection was down start again when it is back.
    pub(super) fn follow_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let offline = !self.session.read(cx).is_connected();
        if std::mem::replace(&mut self.attachments.offline, offline) && !offline {
            self.retry_failed(window, cx);
        }
    }

    /// The server deletes what was uploaded for a message that will not be sent.
    pub(super) fn discard(&mut self, attachment: &Attachment, cx: &mut Context<Self>) {
        let running = self.attachments.uploads.remove(&attachment.id);
        let stored = match &attachment.upload {
            Upload::Ready(id) => Some(id.clone()),
            _ => running.and_then(|running| running.minted.get().cloned()),
        };
        // The queued message being edited still holds it.
        let kept = |id: &String| {
            let editing = self.editing.as_ref();
            editing.is_some_and(|editing| editing.kept.contains(id))
        };
        if let Some(id) = stored.filter(|id| !kept(id)) {
            self.session.update(cx, |session, cx| {
                session.rpc(
                    "attachments.delete",
                    json!({ "attachmentId": id }),
                    cx,
                    |_, _, _| {},
                );
            });
        }
    }

    /// The close button of a tile or a file row.
    pub fn remove_attachment(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(attachment) = self.attachment_mut(id).cloned() else {
            return;
        };
        let text = self.input.read(cx).value().to_string();
        if attachment.image && text.contains(&attachment.context_id()) {
            let request = ConfirmRemoveImage {
                composer: cx.entity(),
                id: attachment.id,
                name: attachment.name,
            };
            let session = cx.global::<crate::session::SessionHandle>().0.clone();
            session.update(cx, |_, cx| cx.emit(request));
            return;
        }
        self.drop_attachment(id, window, cx);
    }

    /// Removes an attachment and every reference to it.
    pub fn drop_attachment(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(attachment) = self.attachment_mut(id).cloned() else {
            return;
        };
        for list in self.attachments.lists.values_mut() {
            list.retain(|held| held.id != id);
        }
        self.attachments.held = false;
        self.discard(&attachment, cx);
        let text = self.input.read(cx).value().to_string();
        let context = attachment.context_id();
        if text.contains(&context) {
            let kept = crate::chips::without_reference(&text, &context);
            self.set_text(&kept, window, cx);
        }
        self.focus(window, cx);
        cx.notify();
    }

    /// A file goes with its reference, and comes back when undo brings that back
    /// (`reconcileAttachmentContextReferences`). Images stay: their tile removes them.
    pub(super) fn reconcile_files(&mut self, text: &str, cx: &App) {
        let Some(key) = self
            .draft_key()
            .filter(|key| self.attachment_key(cx).as_ref() == Some(key))
        else {
            return;
        };
        let state = &mut self.attachments;
        let (back, parked) = std::mem::take(&mut state.parked)
            .into_iter()
            .partition(|file: &Attachment| text.contains(&file.context_id()));
        state.parked = parked;
        let Some(list) = state.lists.get_mut(&key).filter(|list| !list.is_empty()) else {
            if !back.is_empty() {
                state.lists.insert(key, back);
            }
            return;
        };
        let (kept, gone): (Vec<_>, Vec<_>) = std::mem::take(list)
            .into_iter()
            .partition(|file| file.image || text.contains(&file.context_id()));
        *list = kept;
        list.extend(back);
        state.parked.extend(gone);
    }

    /// Sends the message Enter was pressed on, once its attachments are ready.
    pub(super) fn send_held(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.attachments.held && self.attachments_ready(cx) {
            self.attachments.held = false;
            self.submit_as(self.attachments.held_as, window, cx);
        }
    }

    pub(super) fn attachments_ready(&self, cx: &App) -> bool {
        self.attached(cx)
            .iter()
            .all(|attachment| matches!(attachment.upload, Upload::Ready(_)))
    }

    /// Whether every question's attachments are uploaded.
    pub(super) fn answers_ready(&self, request: &str) -> bool {
        let prefix = format!("question:{request}:");
        self.attachments
            .lists
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .flat_map(|(_, list)| list)
            .all(|attachment| matches!(attachment.upload, Upload::Ready(_)))
    }

    /// `attachmentsByQuestionId` of an answer.
    pub(super) fn answer_attachments(&self, request: &str) -> serde_json::Map<String, Value> {
        let prefix = format!("question:{request}:");
        self.attachments
            .lists
            .iter()
            .filter_map(|(key, list)| {
                let wire: Vec<_> = list.iter().filter_map(Attachment::wire).collect();
                let question = key.strip_prefix(&prefix)?;
                (!wire.is_empty()).then(|| (question.to_owned(), json!(wire)))
            })
            .collect()
    }

    pub(super) fn forget_answers(&mut self, request: &str) {
        let prefix = format!("question:{request}:");
        self.attachments
            .lists
            .retain(|key, _| !key.starts_with(&prefix));
    }

    /// Holds a send whose attachments are still on their way, starting failed ones again.
    pub(super) fn hold(
        &mut self,
        intent: super::Intent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.attachments.held = true;
        self.attachments.held_as = intent;
        let failed: Vec<String> = self
            .attached(cx)
            .iter()
            .filter(|attachment| matches!(attachment.upload, Upload::Failed(_)))
            .map(|attachment| attachment.id.clone())
            .collect();
        for id in failed {
            self.start_upload(&id, window, cx);
        }
        cx.notify();
    }

    /// The draft's attachments, taken for a message that is on its way. Files parked by a deleted
    /// reference are of no more use.
    pub(super) fn take_attachments(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.draft_key() {
            self.attachments.lists.remove(&key);
        }
        for file in std::mem::take(&mut self.attachments.parked) {
            self.discard(&file, cx);
        }
    }

    /// A message that could not be sent comes back to its draft, after anything typed since.
    /// The server may have claimed its uploads, so they are sent again.
    pub(super) fn restore(
        &mut self,
        selection: &Selection,
        message: &Outgoing,
        contexts: HashMap<String, Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = match selection {
            Selection::Thread(id) | Selection::Draft { id, .. } => id.clone(),
            Selection::None => return,
        };
        let (text, attachments) = (&message.text, &message.attachments);
        let list = self.attachments.lists.entry(key.clone()).or_default();
        list.extend(attachments.iter().cloned());
        let merge = |current: &str| {
            if current.trim().is_empty() {
                text.clone()
            } else if text.is_empty() {
                current.to_owned()
            } else {
                format!("{current}\n\n{text}")
            }
        };
        if self.draft_key().as_ref() != Some(&key) {
            let saved = saved_drafts(cx).entry(key.clone()).or_default();
            saved.attached += attachments.len();
            saved.text = merge(&saved.text);
            saved.terminal_contexts.extend(contexts);
            saved.reply = saved.reply.take().or_else(|| message.reply.clone());
            self.note_away(&key, cx);
        } else {
            self.terminal_contexts.extend(contexts);
            self.reply = self.reply.take().or_else(|| message.reply.clone());
            if self.question_request.is_some() {
                let stashed = self.stashed_prompt.take().unwrap_or_default();
                self.stashed_prompt = Some(merge(&stashed));
            } else {
                let current = self.input.read(cx).value().to_string();
                self.set_text(&merge(&current), window, cx);
            }
        }
        for attachment in attachments {
            self.start_upload(&attachment.id, window, cx);
        }
    }

    fn full_access(&self, cx: &App) -> bool {
        let provider = self.effective_model(cx).map(|model| model.instance_id);
        let session = self.session.read(cx);
        session.compatible_runtime_mode(provider.as_deref(), cx).1 == RuntimeMode::FullAccess
    }

    /// Ctrl+V with files or an image, or with enough text to become a file. False leaves the
    /// paste to the editor.
    pub(super) fn paste(
        &mut self,
        plain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(item) = cx.read_from_clipboard() else {
            return false;
        };
        let text = item.text().unwrap_or_default();
        if text.is_empty() {
            let mut paths = Vec::new();
            let mut images = Vec::new();
            for entry in item.into_entries() {
                match entry {
                    ClipboardEntry::ExternalPaths(files) => paths.extend_from_slice(files.paths()),
                    ClipboardEntry::Image(image) => {
                        let mime = image.format.mime_type();
                        let extension = mime.rsplit('/').next().unwrap_or("png");
                        images.push(Incoming::bytes(
                            &format!("image.{extension}"),
                            mime,
                            image.bytes,
                        ));
                    }
                    ClipboardEntry::String(_) => {}
                }
            }
            if !paths.is_empty() {
                self.attach_paths(paths, window, cx);
                return true;
            }
            let pasted = !images.is_empty();
            let key = self.attachment_key(cx);
            self.stage(key, images, window, cx);
            return pasted;
        }
        if plain {
            self.input
                .update(cx, |input, cx| input.replace(text, window, cx));
            return true;
        }
        self.fold_paste(text, window, cx)
    }

    /// `foldPastedText`: a large paste becomes `pasted-text.txt`.
    fn fold_paste(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let input = self.input.read(cx);
        let over =
            input.value().encode_utf16().count() + text.encode_utf16().count() > MAX_INPUT_CHARS;
        if !over && text.len() < PASTE_THRESHOLD {
            return false;
        }
        let limit = self.file_limit(cx);
        let full = self.attached(cx).len() >= attachments::MAX_ATTACHMENTS;
        let refused = if limit.is_none() || full || !self.question_takes_files(cx) {
            Some((
                t("Pasted text is too large for this message"),
                t("Remove some text or an attachment, then paste again."),
            ))
        } else if limit.is_some_and(|limit| text.len() as u64 > limit) {
            Some((
                t("Pasted text is too large to attach"),
                t("Reduce the clipboard contents or save a smaller excerpt as a file."),
            ))
        } else {
            None
        };
        if let Some((title, description)) = refused {
            if over {
                toast::show(
                    Toast::new(toast::Kind::Error, title).description(description),
                    cx,
                );
            }
            return over;
        }
        let taken = |name: &str| {
            self.attached(cx)
                .iter()
                .any(|held| held.name.eq_ignore_ascii_case(name))
        };
        let name = std::iter::once("pasted-text.txt".to_owned())
            .chain((2..).map(|n| format!("pasted-text-{n}.txt")))
            .find(|name| !taken(name))
            .unwrap_or_default();
        let mut file = Incoming::bytes(&name, "text/plain;charset=utf-8", text.into_bytes());
        file.pasted_text = true;
        let size = attachments::size_label(file.size);
        let key = self.attachment_key(cx);
        self.stage(key, vec![file], window, cx);
        toast::show(
            Toast::new(
                toast::Kind::Info,
                tr!("Large paste attached as {name}", name),
            )
            .description(tr!(
                "{size} · Use {shortcut} to keep a large paste inline.",
                size,
                shortcut = "Ctrl+Shift+V"
            )),
            cx,
        );
        true
    }

    fn pick(&mut self, folders: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.attachments.menu = false;
        cx.notify();
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: !folders,
            directories: folders,
            multiple: !folders,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match picked.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(_)) => {
                    let title = if folders {
                        t("Couldn't open the folder picker")
                    } else {
                        "Couldn't open the file picker"
                    };
                    let _ = cx.update(|_, cx| {
                        toast::show(Toast::new(toast::Kind::Error, title), cx);
                    });
                    return;
                }
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if folders {
                    for path in paths {
                        let link = crate::mentions::file_link(&path.to_string_lossy());
                        this.insert_at_end(&format!("{link} "), window, cx);
                    }
                } else {
                    this.attach_paths(paths, window, cx);
                    this.focus(window, cx);
                }
            });
        })
        .detach();
    }

    pub fn toggle_attach_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.read(cx).is_local() {
            self.attachments.menu = !self.attachments.menu;
            cx.notify();
        } else {
            self.pick(false, window, cx);
        }
    }

    /// `ComposerAttachButton`: opens the file picker, or on this computer's own server a menu
    /// that also offers a folder.
    pub(super) fn attach_button(&self, theme: &Theme, cx: &Context<Self>) -> Option<AnyElement> {
        if self.file_limit(cx).is_none() || !self.question_takes_files(cx) {
            return None;
        }
        let local = self.session.read(cx).is_local();
        let (hover, open) = (theme.accent, self.attachments.menu);
        let menu = open.then(|| {
            let row = |id: &'static str, glyph: &'static str, label: &'static str| {
                crate::menu::row(id, theme)
                    .child(crate::menu::glyph(glyph, theme.muted_foreground))
                    .child(crate::menu::Name(label.into()))
            };
            deferred(
                div()
                    .occlude()
                    .absolute()
                    .bottom(dp(32.))
                    .left_0()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.attachments.menu = false;
                        cx.notify();
                    }))
                    .child(
                        crate::menu::surface(theme)
                            .child(row("attach-files", "file", t("Files…")).on_click(
                                cx.listener(|this, _, window, cx| this.pick(false, window, cx)),
                            ))
                            .child(row("attach-folder", "folder", t("Folder…")).on_click(
                                cx.listener(|this, _, window, cx| this.pick(true, window, cx)),
                            )),
                    ),
            )
            .with_priority(1)
        });
        Some(
            div()
                .relative()
                .child(
                    div()
                        .id("attach")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(dp(28.))
                        .rounded(radius())
                        .cursor_pointer()
                        .when(open, |button| button.bg(hover))
                        .hover(move |style| style.bg(hover))
                        .child(icon("paperclip", dp(16.), theme.muted_foreground).mt(dp(2.)))
                        .when(!open, |button| {
                            button.tip(if local {
                                t("Attach files or a folder")
                            } else {
                                t("Attach files")
                            })
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_attach_menu(window, cx);
                        })),
                )
                .children(menu)
                .into_any_element(),
        )
    }

    /// `ComposerAttachmentMediaRow` and `ComposerAttachmentFileList`, above the editor.
    pub(super) fn attachment_strip(&self, theme: &Theme, cx: &Context<Self>) -> Vec<AnyElement> {
        let attached = self.attached(cx);
        let mut strip = Vec::new();
        if attached.iter().any(|file| file.image || file.is_video()) {
            strip.push(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .mb_3()
                    .px_1()
                    .children(
                        attached
                            .iter()
                            .filter(|file| file.image || file.is_video())
                            .map(|file| tile(file, theme, cx)),
                    )
                    .into_any_element(),
            );
        }
        // Outside a question every file has its chip in the text.
        if self.active_question(cx).is_some() {
            let files: Vec<AnyElement> = attached
                .iter()
                .filter(|file| !file.image && !file.is_video())
                .map(|file| file_row(file, theme, cx))
                .collect();
            if !files.is_empty() {
                strip.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .mb_3()
                        .px_1()
                        .children(files)
                        .into_any_element(),
                );
            }
        }
        strip
    }

    /// The draft's chips by token id, for the editor to draw.
    pub(super) fn attachment_chips(&self, cx: &Context<Self>) -> Rc<HashMap<String, Attachment>> {
        Rc::new(
            self.attached(cx)
                .iter()
                .map(|attachment| (attachment.id.clone(), attachment.clone()))
                .collect(),
        )
    }

    /// Opens an attachment: images in the lightbox with the draft's others, files in a preview. A
    /// failed one uploads again instead.
    pub fn open_attachment(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(attachment) = self.attachment_mut(id).cloned() else {
            return;
        };
        if !attachment.image && matches!(attachment.upload, Upload::Failed(_)) {
            self.start_upload(id, window, cx);
            return;
        }
        if attachment.upload == Upload::Preparing {
            return;
        }
        let shown: Vec<&Attachment> = if attachment.image {
            self.attached(cx)
                .iter()
                .filter(|held| held.image && held.upload != Upload::Preparing)
                .collect()
        } else {
            vec![&attachment]
        };
        let event = crate::attachment_view::OpenAttachments {
            index: shown.iter().position(|held| held.id == id).unwrap_or(0),
            items: shown.into_iter().map(Into::into).collect(),
        };
        let session = cx.global::<crate::session::SessionHandle>().0.clone();
        session.update(cx, |_, cx| cx.emit(event));
    }

    #[cfg(automation)]
    pub fn click_attachment(
        &mut self,
        index: usize,
        remove: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let id = self
            .attached(cx)
            .get(index)
            .map(|attachment| attachment.id.clone())
            .ok_or("no such attachment")?;
        if remove {
            self.remove_attachment(&id, window, cx);
        } else {
            self.open_attachment(&id, window, cx);
        }
        Ok(())
    }

    /// `heldComposerSendBannerItem`.
    pub(super) fn held_banner(&self, cx: &App) -> Option<String> {
        self.attachments.held.then(|| {
            match self
                .attached(cx)
                .iter()
                .filter(|held| held.upload == Upload::Preparing)
                .count()
            {
                0 => t("Sending message").into(),
                count => tr!("Sending once {count} images are ready", count),
            }
        })
    }

    pub(super) fn cancel_hold(&mut self, cx: &mut Context<Self>) -> bool {
        let held = std::mem::take(&mut self.attachments.held);
        if held {
            cx.notify();
        }
        held
    }
}

const FOLDER_REMOTE: &str = "Folders can only be referenced on a server running on this computer";

/// `variant="media-close" size="icon-xs"`.
fn tile_button(id: String, glyph: &'static str) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(gpui_kit::SharedString::from(id))
        .absolute()
        .flex()
        .items_center()
        .justify_center()
        .size(dp(24.))
        .rounded(radius())
        .border_1()
        .border_color(gpui_kit::white().opacity(0.2))
        .bg(gpui_kit::black().opacity(0.65))
        .cursor_pointer()
        .hover(|style| style.bg(gpui_kit::black().opacity(0.8)))
        .child(icon(glyph, dp(14.), gpui_kit::white()))
}

fn tile(file: &Attachment, theme: &Theme, cx: &Context<Composer>) -> AnyElement {
    let (open, remove, retry) = (file.id.clone(), file.id.clone(), file.id.clone());
    let status = match &file.upload {
        Upload::Preparing => Some(t("Preparing").to_owned()),
        Upload::Sending(percent) => Some(format!("{percent}%")),
        _ => None,
    };
    let picture = match &file.thumbnail {
        Some(image) => img(image.clone())
            .size_full()
            .rounded(radius())
            .object_fit(ObjectFit::Cover)
            .into_any_element(),
        None => icon(
            if file.image { "image" } else { "play" },
            dp(16.),
            if file.image {
                theme.secondary_label
            } else {
                gpui_kit::white()
            },
        )
        .into_any_element(),
    };
    div()
        .id(gpui_kit::SharedString::from(format!("tile-{}", file.id)))
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(64.))
        .rounded(radius())
        .overflow_hidden()
        .border_1()
        .border_color(theme.border.opacity(0.8))
        .bg(if file.image {
            theme.background
        } else {
            gpui_kit::black()
        })
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, window, cx| {
            this.open_attachment(&open, window, cx);
        }))
        .child(picture)
        .children(status.map(|status| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .px_1()
                .bg(theme.background.opacity(0.85))
                .text_size(dp(10.))
                .line_height(dp(14.))
                .text_center()
                .text_color(theme.foreground)
                .child(status)
        }))
        .children(match &file.upload {
            Upload::Failed(reason) => Some(
                tile_button(format!("retry-{}", file.id), "refresh-cw")
                    .left(dp(4.))
                    .bottom(dp(4.))
                    .tip(reason.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.start_upload(&retry, window, cx);
                    })),
            ),
            _ => None,
        })
        .child(
            tile_button(format!("remove-{}", file.id), "x")
                .right(dp(4.))
                .top(dp(4.))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.remove_attachment(&remove, window, cx);
                })),
        )
        .into_any_element()
}

fn file_row(file: &Attachment, theme: &Theme, cx: &Context<Composer>) -> AnyElement {
    let (open, remove, retry) = (file.id.clone(), file.id.clone(), file.id.clone());
    let button = |id: String, glyph: &'static str| {
        let hover = theme.accent;
        div()
            .id(gpui_kit::SharedString::from(id))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(24.))
            .rounded(radius())
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(icon(glyph, dp(14.), theme.muted_foreground))
    };
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_2()
        .py_1()
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.foreground)
        .child(crate::file_icons::entry_icon(&file.name, dp(16.), theme))
        .child(
            div()
                .id(gpui_kit::SharedString::from(format!("file-{}", file.id)))
                .flex_1()
                .min_w_0()
                .truncate()
                .cursor_pointer()
                .hover(Styled::underline)
                .child(file.name.clone())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_attachment(&open, window, cx);
                })),
        )
        .child(
            div()
                .flex_none()
                .text_xs()
                .text_color(theme.secondary_label)
                .child(match &file.upload {
                    Upload::Sending(percent) => format!("{percent}%"),
                    _ => attachments::size_label(file.size),
                }),
        )
        .children(match &file.upload {
            Upload::Failed(reason) => Some(
                button(format!("retry-{}", file.id), "refresh-cw")
                    .tip(reason.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.start_upload(&retry, window, cx);
                    })),
            ),
            _ => None,
        })
        .child(
            button(format!("remove-{}", file.id), "x").on_click(cx.listener(
                move |this, _, window, cx| {
                    this.remove_attachment(&remove, window, cx);
                },
            )),
        )
        .into_any_element()
}

/// `HeldComposerSendStatus`, in the banner's slots.
pub(super) fn held_row(label: String, theme: &Theme, cx: &Context<Composer>) -> gpui_kit::Div {
    super::notice_row(
        "loader-circle",
        label,
        t("Edit or press Esc to cancel"),
        super::notice_button("cancel-held", t("Cancel"), theme).on_click(cx.listener(
            |this, _, _, cx| {
                this.cancel_hold(cx);
            },
        )),
        theme,
    )
}

/// The chip of a draft attachment (`FileContextChip`, `ImageContextChip`).
pub(super) fn draft_chip(
    attachment: &Attachment,
    composer: gpui_kit::WeakEntity<Composer>,
    cx: &App,
) -> AnyElement {
    let theme = theme(cx);
    let failed = matches!(attachment.upload, Upload::Failed(_));
    let glyph = if failed && !attachment.image {
        "refresh-cw"
    } else {
        crate::chips::attachment_glyph(attachment.image, &attachment.name)
    };
    let ink = if failed {
        theme.error_foreground
    } else {
        theme.foreground
    };
    let suffix = match &attachment.upload {
        Upload::Sending(percent) => Some(format!("{percent}%")),
        _ => None,
    };
    let id = attachment.id.clone();
    crate::chips::attachment_chip(glyph, &attachment.name, suffix, ink)
        .id(gpui_kit::SharedString::from(format!("draft-{id}")))
        .cursor_pointer()
        .tip(attachment.tooltip())
        .on_click(move |_, window, cx| {
            let _ = composer.update(cx, |this, cx| this.open_attachment(&id, window, cx));
        })
        .into_any_element()
}
