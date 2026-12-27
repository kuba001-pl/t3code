//! The app's connection to one T3 server and the state views read: pairing, the socket's
//! health, the provider catalog, the shell (projects and threads) and the open thread.
//!
//! Two entities, so a streamed token repaints only the timeline: [`Session`] (connection,
//! config, shell, selection) and [`ThreadModel`] (the open thread's detail and list state).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::{
    App, AppContext, Context, Entity, EventEmitter, FollowMode, ListAlignment, ListOffset,
    ListState, SharedString, Task, px,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use t3_client::store::{NeedsResync, RowsChange, ShellState, ThreadChange, ThreadDetail};
use t3_client::t3_protocol::commands::{
    Command, InitialMessage, MessageDispatch, RuntimeRequestRespond, ThreadLaunch,
    WorkspaceStrategy,
};
use t3_client::t3_protocol::common::{
    ApprovalDecision, ChatAttachment, CreationSource, InteractionMode, ModelSelection, ProjectId,
    RunId, ThreadId, new_id,
};
use t3_client::t3_protocol::errors::RpcError;
use t3_client::t3_protocol::serde_util::Extra;
use t3_client::t3_protocol::shell::{ServerKey, ThreadShell};
use t3_client::t3_protocol::thread::{ThreadSnapshot, ThreadStreamItem, TurnItemBody};
use t3_client::{
    CallError, Client, ConnectionStatus, ResumeCursor, StreamEvent, ThreadSubscribeOptions,
};
use tokio::sync::watch;

mod arrange;
pub mod balance;
mod cache;
pub mod checkout;
pub mod clones;
pub mod diagnosis;
pub mod fallback;
pub mod folder_check;
pub mod grants;
pub mod handover;
mod hosted;
pub mod machine;
mod outdated_server;
pub mod picks;
pub mod pull_routing;
pub mod queue;
pub mod rewind;
pub mod server_update;
pub mod side_chat;
pub mod tasks;
mod tool_icons;
pub mod triage;

use crate::attachments::Attachment;
use crate::bridge::{self, Batch, Pump};
use crate::composer::Intent;
use crate::environments;
use crate::i18n::t;
use crate::prefs::dp;
use crate::thread_list::Group;
use crate::timeline::{self, Row, Timeline};
use crate::work_log::detail::Details;
pub use arrange::DropStep;
pub use machine::Machine;
pub use server_update::channel as release_channel;

/// A command lost with its socket is re-sent (same command id) at most this often
/// (`commands.ts` `MAX_LOST_TRANSPORT_RESENDS`).
const MAX_LOST_TRANSPORT_RESENDS: usize = 2;
/// Stop ignores repeat presses for the run it is stopping this long (`STOP_PENDING_MAX_MS`).
const STOP_PENDING_MAX: Duration = Duration::from_secs(10);
/// `acceptTextDeltas` is dropped after this many deltas failed to line up (`threads.ts`).
const MAX_DELTA_MISMATCHES: u8 = 2;

/// The pairing screen's form.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pairing {
    pub error: Option<SharedString>,
    pub busy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Selection {
    None,
    Thread(ThreadId),
    /// A new thread in this project; it is created by the first send.
    Draft {
        project: ProjectId,
        /// The thread it becomes, so its terminal and device sessions carry over
        /// (`draftThread.threadId`).
        id: ThreadId,
    },
}

/// What an unsent new thread keeps besides its text (`DraftSessionState`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftHome {
    pub project: ProjectId,
    pub group: Option<Group>,
    pub created_at: i64,
}

/// Emitted when the open thread changes, so the composer can reset.
pub struct SelectionChanged;

/// A message from the composer. `text` is what the user typed, which can be nothing when there
/// are attachments.
#[derive(Clone)]
pub struct Outgoing {
    pub text: String,
    pub context: Option<Value>,
    pub attachments: Vec<Attachment>,
    /// The record of the response it replies to, which `context` holds too.
    pub reply: Option<Value>,
    /// Starts a fresh provider session (`/clear`).
    pub fresh: bool,
    /// The history is compacted first, and the message waits behind that.
    pub compact: bool,
    pub delivery: queue::Delivery,
}

impl Outgoing {
    fn body(&self) -> String {
        let text = if self.text.is_empty() {
            crate::attachments::BOOTSTRAP_PROMPT
        } else {
            &self.text
        };
        match &self.reply {
            Some(record) => crate::reply::with_reference(text, record),
            None => text.to_owned(),
        }
    }

    fn wire(&self) -> Vec<ChatAttachment> {
        self.attachments
            .iter()
            .filter_map(Attachment::wire)
            .collect()
    }
}

/// A send failed after the composer cleared its text: put `message` back into the draft of
/// `selection`.
pub struct DraftRestored {
    pub selection: Selection,
    pub message: Outgoing,
    pub focus: bool,
}

/// The app's session, for renderers that have only `App` (message chips).
pub struct SessionHandle(pub Entity<Session>);

/// What a thread's pull request badge shows.
pub struct PrBadge {
    pub glyph: &'static str,
    pub tone: gpui_kit::Hsla,
    pub text: String,
    /// The one pull request it names; without it the badge opens the list.
    pub url: Option<String>,
}

#[derive(Clone, PartialEq)]
pub struct PrObservation {
    pub state: String,
    /// Absent from an answer: the link's snapshot then decides.
    pub is_draft: Option<bool>,
}

impl gpui_kit::Global for SessionHandle {}

pub struct Session {
    pub pairing: Pairing,
    /// Every saved server, in saved order. `current` names the one the open thread or draft is
    /// on, which the session dereferences to; `no_machine` stands in while there is none.
    pub machines: Vec<Rc<Machine>>,
    pub current: ServerKey,
    /// The checkout being prepared for a new thread: the pull request and what it is for.
    pub pull_checkout: Option<(String, checkout::Why)>,
    no_machine: Rc<Machine>,
    last_key: ServerKey,
    links: HashMap<ServerKey, machine::Link>,
    pull_memory: pull_routing::Memory,
    /// The main session, when this one shows a thread beside it ([`Session::hosted`]).
    host: Option<Entity<Session>>,
    /// `sharedPullRequestSummaryAtom` in miniature: the state each pull request URL last
    /// answered with (list or detail, not branch status), which tints a thread's link badge.
    pub observed_prs: HashMap<String, PrObservation>,
    /// The state of each thread's first linked issue, by [`issue_key`]; `None` until it answers.
    issue_states: HashMap<String, Option<Value>>,
    /// The terminals in which a program runs, by thread; the terminal drawer keeps it.
    running_terminals: HashMap<ThreadId, Vec<String>>,
    tasks: Option<tasks::Tasks>,
    pub sign_ins: crate::mcp_sign_in::Held,
    /// Project favicons being fetched, by `project_icon::favicon_key`.
    favicon_loading: HashSet<String>,
    /// The clones a toast was shown for, by project, and those the user is following in the
    /// project's own composer.
    told_clones: HashMap<ProjectId, clones::Told>,
    quiet_clones: HashSet<ProjectId>,
    /// Clones being started, which get no toast yet.
    held_clones: HashSet<ProjectId>,
    waiting: Vec<clones::Waiting>,
    copies: HashMap<ProjectId, clones::Copy>,
    /// The sidebar footer's undo notice (`useThreadUndoNotice`).
    pub undo: Option<UndoNotice>,
    /// mod+z undoes the notice even from a text field until another key is pressed.
    pub undo_claims_shortcut: bool,
    /// The thread group the open draft's thread joins ("New thread in group").
    pub draft_group: Option<Group>,
    pub shell: ShellState,
    /// Bumped whenever `shell` changes, so views can skip unrelated notifications.
    pub shell_version: u64,
    /// Bumped whenever a machine's config or the current machine changes.
    pub config_version: u64,
    pub selection: Selection,
    /// When the open draft was started, in milliseconds.
    draft_created: i64,
    pub page: Page,
    pub thread: Entity<ThreadModel>,
    /// Where a new thread runs (the draft's branch toolbar): the checkout on its branch, or a
    /// new worktree from a base ref.
    pub draft_workspace: WorkspaceStrategy,
    /// What went wrong last on a thread or draft (`localServerErrorsByThreadKey`).
    failed: HashMap<ThreadId, SharedString>,
    folder_check: folder_check::FolderCheck,
    /// Approvals and questions answered (or being answered) this connection; their buttons are
    /// disabled so one click sends one response (`respondingRequestIds`).
    pub responding: HashSet<String>,
    /// Threads whose Resume is on its way.
    resuming: HashSet<ThreadId>,
    /// "Edit from here" on its way.
    pub rewinding: Option<rewind::Rewinding>,
    /// The composer's text links a triage playbook.
    pub triage_draft: bool,
    /// Threads whose next message starts a fresh provider session (`freshSessionArms`).
    pub fresh: HashSet<ThreadId>,
    /// The branch the checkout of a thread is on, where the thread last ran on another.
    pub moved_branch: Option<(ThreadId, String)>,
    /// The run Stop is stopping, so repeat presses send nothing until it ends or times out.
    interrupting: Option<(RunId, Task<()>)>,
    /// The thread whose "opened" visit waits for its shell row, and the last visit sent.
    open_visit: Option<ThreadId>,
    /// What was searched for when the palette opened a thread; the server ranks it by that.
    pub picked_for: Option<String>,
    last_visit: Option<(ThreadId, String)>,
    side_chat: Option<side_chat::Starting>,
    balance: balance::Balance,
    /// Servers being updated, or whose update failed.
    server_updates: HashMap<ServerKey, server_update::Update>,
}

/// An empty state's Add project button: the workspace opens the palette's Add project view.
pub struct OpenAddProject;

/// Why a unary call failed, with the server's own error when it sent one.
pub struct CallFailure {
    pub message: String,
    pub error: Option<Box<RpcError>>,
}

/// Opens settings on a page path (`/settings/...`), from the sidebar footer and the palette.
pub struct OpenSettings(pub &'static str);

/// Opens the Projects settings on one project (`openProjectSettings`).
pub struct OpenProjectSettings(pub ProjectId);

/// The main column's page: the chat (a thread or a draft) or a utility page the sidebar footer
/// opens (`/issues`, `/pull-requests`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Chat,
    Issues,
    PullRequests,
    Workflows,
}

impl EventEmitter<crate::file_link::OpenFileLink> for Session {}
impl EventEmitter<OpenSettings> for Session {}

/// Opens the provider settings on one agent.
pub struct OpenProvider(pub String);

impl EventEmitter<OpenProvider> for Session {}
impl EventEmitter<OpenProjectSettings> for Session {}

/// The sidebar footer's Usage button (`/usage`).
pub struct OpenUsage;
impl EventEmitter<OpenUsage> for Session {}

/// A pull request link clicked with `pullRequestLinksOpenInApp` on: the workspace shows it in
/// the thread's right panel (`openChangeRequest`).
pub struct OpenPullRequest {
    pub thread_id: ThreadId,
    pub url: String,
}

impl EventEmitter<OpenPullRequest> for Session {}

/// A sidebar badge for linked items: the workspace opens the thread's Linked items tab.
pub struct OpenLinkedItems(pub ThreadId);

impl EventEmitter<OpenLinkedItems> for Session {}

/// A row's running terminal: the workspace opens the thread with that terminal showing.
pub struct OpenTerminal {
    pub thread: ThreadId,
    pub terminal: String,
}

impl EventEmitter<OpenTerminal> for Session {}

/// A thread's "Open run": the workspace shows the workflow run the thread is a step of.
pub struct OpenWorkflowRun(pub ServerKey, pub String);

/// Asks the workspace for the list of workflow runs, whatever Workflows shows now.
pub struct OpenWorkflowRuns;

impl EventEmitter<OpenWorkflowRun> for Session {}
impl EventEmitter<OpenWorkflowRuns> for Session {}

/// A snooze menu's "Custom…": the workspace opens the custom snooze dialog for these threads.
pub struct RequestCustomSnooze(pub Vec<ThreadId>);

impl EventEmitter<RequestCustomSnooze> for Session {}

/// Opens "Share with guest" for a thread (`openGuestShareDialog`).
pub struct RequestGuestShare(pub ThreadId);

impl EventEmitter<RequestGuestShare> for Session {}

/// Opens the dialog that adds a thread to a group, or edits a group.
pub struct RequestThreadGroup(pub crate::thread_groups::Request);

impl EventEmitter<RequestThreadGroup> for Session {}

impl EventEmitter<crate::subagents::OpenSubagent> for Session {}

/// Opens "Move thread to project" (`openThreadWorkspaceDialog`).
pub struct RequestThreadMove {
    pub thread: ThreadId,
    pub to: Whereto,
}

/// Where a thread's work moves (`ThreadWorkspaceDestination`).
#[derive(Clone, PartialEq, Eq)]
pub enum Whereto {
    /// One of the projects, or the one picked already.
    Project(Option<ProjectId>),
    /// An empty folder without a project.
    Scratch,
    Folder(Folder),
}

/// Whose folder a picked one replaces.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Folder {
    Project,
    Thread,
}

/// Opens find in the thread that opens.
pub struct FindInOpenThread(pub crate::palette::FindAt);

impl EventEmitter<RequestThreadMove> for Session {}
impl EventEmitter<FindInOpenThread> for Session {}

/// Opens "Add to another machine" for a project (`openAddProjectToMachine`).
pub struct RequestAddToMachine {
    pub project: ProjectId,
    /// The machine picked already.
    pub target: Option<ServerKey>,
}

impl EventEmitter<RequestAddToMachine> for Session {}

/// Opens "Continue on another machine" (`openThreadHandoffDialog`).
pub struct RequestThreadHandoff(pub ThreadId);

impl EventEmitter<RequestThreadHandoff> for Session {}

#[derive(Clone, Copy)]
pub enum ThreadExit {
    Unpin,
    Archive,
    Delete,
}

/// Unpins, archives or deletes threads, after asking when the matching `confirmThread*`
/// setting is on. `group` names the group they were picked through.
pub struct RequestThreadExit {
    pub exit: ThreadExit,
    pub group: Option<String>,
    pub threads: Vec<ThreadId>,
}

impl RequestThreadExit {
    pub fn one(exit: ThreadExit, thread: ThreadId) -> Self {
        Self {
            exit,
            group: None,
            threads: vec![thread],
        }
    }
}

impl EventEmitter<RequestThreadExit> for Session {}

impl EventEmitter<SelectionChanged> for Session {}
impl EventEmitter<OpenAddProject> for Session {}
impl EventEmitter<DraftRestored> for Session {}
impl EventEmitter<crate::attachment_view::OpenAttachments> for Session {}
impl EventEmitter<crate::attachment_view::AttachFile> for Session {}

impl Session {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut session = Self::disconnected(cx);
        session.load_machines(cx);
        cx.subscribe_self::<SelectionChanged>(|this, _, cx| this.tell_clones(cx))
            .detach();
        cx.observe_self(Self::follow_folder).detach();
        session
    }

    fn disconnected(cx: &mut Context<Self>) -> Self {
        let thread = cx.new(|cx: &mut Context<ThreadModel>| {
            // "Tool calls in chat" changes which rows there are.
            let mut shown = crate::prefs::tool_calls();
            cx.observe_global::<crate::settings::store::ClientSettings>(move |model, cx| {
                let now = crate::prefs::tool_calls();
                if std::mem::replace(&mut shown, now) != now {
                    model.rederive(None, true, cx);
                    cx.notify();
                }
            })
            .detach();
            ThreadModel::new()
        });
        cx.observe(&thread, |this, _, cx| this.follow_rewind(cx))
            .detach();
        Self {
            pairing: Pairing::default(),
            machines: Vec::new(),
            current: 0,
            no_machine: Rc::new(Machine::none()),
            last_key: 0,
            links: HashMap::new(),
            pull_memory: pull_routing::Memory::default(),
            host: None,
            favicon_loading: HashSet::new(),
            told_clones: HashMap::new(),
            quiet_clones: HashSet::new(),
            held_clones: HashSet::new(),
            waiting: Vec::new(),
            copies: HashMap::new(),
            observed_prs: HashMap::new(),
            issue_states: HashMap::new(),
            running_terminals: HashMap::new(),
            tasks: None,
            sign_ins: crate::mcp_sign_in::Held::default(),
            undo: None,
            undo_claims_shortcut: false,
            draft_group: None,
            shell: ShellState::default(),
            shell_version: 0,
            config_version: 0,
            selection: Selection::None,
            pull_checkout: None,
            draft_created: 0,
            page: Page::Chat,
            thread,
            draft_workspace: WorkspaceStrategy::Root { branch: None },
            failed: HashMap::new(),
            folder_check: folder_check::FolderCheck::default(),
            responding: HashSet::new(),
            resuming: HashSet::new(),
            rewinding: None,
            triage_draft: false,
            fresh: HashSet::new(),
            moved_branch: None,
            interrupting: None,
            open_visit: None,
            picked_for: None,
            last_visit: None,
            side_chat: None,
            balance: balance::Balance::default(),
            server_updates: HashMap::new(),
        }
    }

    /// Whether the app has nothing to show but its pairing screen: no server is saved, or the only
    /// one no longer accepts this device.
    pub fn needs_pairing(&self) -> bool {
        match self.machines.as_slice() {
            [] => true,
            [only] => {
                !only.saved.own
                    && matches!(&only.status, ConnectionStatus::Blocked(error) if error.is_refusal())
            }
            _ => false,
        }
    }

    /// Pairs from the pairing screen with `pairing`: a pairing link, or a bare code with `url`.
    pub fn pair(&mut self, url: String, pairing: String, cx: &mut Context<Self>) {
        if self.pairing.busy {
            return;
        }
        let fields = match environments::parse_link(&pairing) {
            Some((host, code)) if url.trim().is_empty() => Ok((host, code)),
            Some((_, code)) => Ok((url, code)),
            None if pairing.trim().is_empty() => Err(t("Enter a pairing token to continue.")),
            None if url.trim().is_empty() => Err("Enter the server URL, or paste a pairing link."),
            None => Ok((url, pairing)),
        };
        let (host, code) = match fields {
            Ok(fields) => fields,
            Err(error) => {
                self.pairing.error = Some(error.into());
                cx.notify();
                return;
            }
        };
        self.pairing = Pairing {
            error: None,
            busy: true,
        };
        cx.notify();
        let paired = self.add_environment(host, code, None, cx);
        cx.spawn(async move |this, cx| {
            let result = paired.await;
            let _ = this.update(cx, |this, cx| {
                this.pairing = Pairing {
                    error: result.err().map(Into::into),
                    busy: false,
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Pairs with the server at `host` and saves it, as another way to reach `route_of` when that
    /// is set. The answer is the machine's name, or why it was not added.
    pub fn add_environment(
        &self,
        host: String,
        code: String,
        route_of: Option<ServerKey>,
        cx: &Context<Self>,
    ) -> Task<Result<String, String>> {
        let expected = route_of.and_then(|key| self.machine(key).saved.id.clone());
        let saved = self.machines.iter().map(|machine| machine.saved.clone());
        let request = bridge::spawn(environments::pair(host, code, expected, saved.collect()));
        cx.spawn(async move |this, cx| {
            let paired = request.await.ok_or("The request was cancelled.")??;
            let label = paired.label.clone();
            this.update(cx, |this, cx| this.save_pairing(paired, cx))
                .map_err(|error| error.to_string())?;
            Ok(label)
        })
    }

    /// The pairing screen's Reload app.
    pub fn reload_pairing(&mut self, cx: &mut Context<Self>) {
        self.pairing = Pairing::default();
        self.retry(self.current, cx);
        cx.notify();
    }

    /// Whether a send can go out now. The web app refuses to send while the socket is down and
    /// keeps the draft (`useComposerSend`: "Not connected: message not sent").
    pub fn can_send(&self) -> bool {
        self.is_connected() && !self.grants.deny("orchestration:operate")
    }

    /// `setThreadError`: what went wrong with something done on a thread or draft, for its banner.
    pub fn fail(&mut self, thread: &str, error: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.failed.insert(thread.to_owned(), error.into());
        cx.notify();
    }

    /// The same for the open thread or draft; `None` takes the last one back.
    pub fn report(&mut self, error: Option<SharedString>, cx: &mut Context<Self>) {
        let (Selection::Thread(id) | Selection::Draft { id, .. }) = &self.selection else {
            return;
        };
        let id = id.clone();
        match error {
            Some(error) => self.fail(&id, error, cx),
            None => self.forgive(&id, cx),
        }
    }

    pub fn forgive(&mut self, thread: &str, cx: &mut Context<Self>) {
        if self.failed.remove(thread).is_some() {
            cx.notify();
        }
    }

    /// What went wrong last on the open thread or draft.
    pub fn thread_failure(&self) -> Option<&SharedString> {
        let (Selection::Thread(id) | Selection::Draft { id, .. }) = &self.selection else {
            return None;
        };
        self.failed.get(id)
    }

    /// Opens a page; the chat comes back on the next thread or draft picked.
    pub fn open_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            cx.notify();
        }
    }

    pub fn select_thread(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.update(cx, |host, cx| host.select_thread(id, cx));
            return;
        }
        // `resolveThreadOpenRoute`: a side chat opens as a tab of its parent.
        let side_chat = self.shell.threads.get(&id).filter(|t| t.is_side_chat());
        if let Some(parent) = side_chat.and_then(|t| t.lineage.parent_thread_id.clone()) {
            self.select_thread(parent.clone(), cx);
            cx.emit(side_chat::OpenSideChat { parent, chat: id });
            return;
        }
        self.open_in_main_view(id, cx);
    }

    /// Opens a thread at one of its messages (`openAssistantCitation`).
    pub fn show_message(&mut self, thread: ThreadId, message: String, cx: &mut Context<Self>) {
        if self.selection != Selection::Thread(thread.clone()) {
            if let Some(host) = &self.host {
                host.update(cx, |host, cx| host.show_message(thread, message, cx));
                return;
            }
            self.open_in_main_view(thread, cx);
        }
        self.thread
            .update(cx, |model, cx| model.show_message(message, cx));
    }

    /// The thread a subagent leads back to, unless its panel is already beside it
    /// (`parentThreadLink`).
    pub fn subagent_parent(&self, thread: &ThreadShell, cx: &App) -> Option<ThreadId> {
        let parent = thread.lineage.parent_thread_id.clone()?;
        let host = self.host.as_ref().map(|host| &host.read(cx).selection);
        (host != Some(&Selection::Thread(parent.clone()))).then_some(parent)
    }

    /// Shows a thread as the main chat, even one that otherwise opens beside its parent.
    pub fn open_in_main_view(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.update(cx, |host, cx| host.open_in_main_view(id, cx));
            return;
        }
        self.open_page(Page::Chat, cx);
        let id = self.moved_to(&id).unwrap_or(id);
        if self.selection == Selection::Thread(id.clone()) {
            return;
        }
        self.selection = Selection::Thread(id.clone());
        self.follow_selection();
        self.open_visit = Some(id.clone());
        self.open_thread(id, cx);
        self.visit_open_thread(cx);
        cx.emit(SelectionChanged);
        cx.notify();
    }

    /// `thread.visit` for the open thread (`threadVisits.ts`, simplified): once when it is opened,
    /// and again when a run finished since the last visit, which clears its Done badge.
    fn visit_open_thread(&mut self, cx: &mut Context<Self>) {
        let Selection::Thread(id) = &self.selection else {
            return;
        };
        let Some(thread) = self.shell.threads.get(id) else {
            return;
        };
        let field = |name: &str| thread.extra.get(name).and_then(Value::as_str);
        // A visit older than the wake would leave the row's Woke standing.
        let woke = crate::snooze::woke_at(thread, crate::time::now_ms());
        let visited_at = thread.updated_at.clone().max(woke.unwrap_or_default());
        let opened = self.open_visit.as_ref() == Some(id);
        let unseen_completion = match (field("latestRunCompletedAt"), field("lastVisitedAt")) {
            (Some(completed), Some(visited)) => completed > visited,
            (Some(_), None) => true,
            _ => false,
        };
        let already_sent = self
            .last_visit
            .as_ref()
            .is_some_and(|(sent_id, sent_at)| sent_id == id && *sent_at >= visited_at);
        if !opened && (!unseen_completion || already_sent) {
            return;
        }
        // Only this window remembers what a session without the right to change threads read.
        if self.grants.deny("orchestration:operate") {
            let id = id.clone();
            self.open_visit = None;
            if let Some(thread) = self.shell.threads.get_mut(&id) {
                thread
                    .extra
                    .insert("lastVisitedAt".into(), visited_at.into());
            }
            return;
        }
        let command = Command::ThreadVisit {
            command_id: new_id(),
            thread_id: id.clone(),
            visited_at: visited_at.clone(),
            opened: opened.then_some(true),
            search_query: opened.then(|| self.picked_for.take()).flatten(),
        };
        self.last_visit = Some((id.clone(), visited_at));
        self.open_visit = None;
        self.dispatch(command, cx, |_, _| {});
    }

    /// Dismisses the row's Woke without opening the thread (`useAcknowledgeThreadWoke`).
    pub fn acknowledge_woke(&mut self, id: ThreadId, woke: String, cx: &mut Context<Self>) {
        let command = Command::ThreadVisit {
            command_id: new_id(),
            thread_id: id,
            visited_at: woke,
            opened: None,
            search_query: None,
        };
        self.dispatch(command, cx, |_, _| {});
    }

    pub fn start_draft(&mut self, project_id: ProjectId, cx: &mut Context<Self>) {
        self.begin_draft(project_id, None, cx);
    }

    /// A draft in a project just made on a machine, which may not be listed yet.
    pub fn start_draft_on(
        &mut self,
        server: ServerKey,
        project: ProjectId,
        cx: &mut Context<Self>,
    ) {
        self.set_current(server);
        self.start_draft(project, cx);
    }

    /// Moves the open draft to a project, with all that is typed in it (`moveDraftToProject`).
    pub fn move_draft(&mut self, project: ProjectId, cx: &mut Context<Self>) {
        if let Some((id, home)) = self.open_draft_home() {
            self.retarget_draft(&id, &project, cx);
            self.open_draft(id, DraftHome { project, ..home }, cx);
        }
    }

    /// The draft's machine picked by hand. "No project" may first have to be opened there.
    pub fn move_draft_to(
        &mut self,
        server: ServerKey,
        project: Option<ProjectId>,
        cx: &mut Context<Self>,
    ) {
        if let Some(project) = project {
            // The shell may not list a project just cloned there yet.
            self.set_current(server);
            self.move_draft(project, cx);
            return;
        }
        let Some((draft, _)) = self.open_draft_home() else {
            return;
        };
        let request = json!({});
        self.rpc_on(
            server,
            "projects.ensureScratch",
            request,
            cx,
            move |this, result, cx| match result {
                Ok(value) => {
                    let still = this.open_draft_home().is_some_and(|(id, _)| id == draft);
                    if let Some(project) = value["projectId"].as_str().filter(|_| still) {
                        this.set_current(server);
                        this.move_draft(project.to_owned(), cx);
                    }
                }
                Err(error) => crate::toast::show(
                    crate::toast::Toast::new(
                        crate::toast::Kind::Error,
                        t("Could not switch machine"),
                    )
                    .description(error),
                    cx,
                ),
            },
        );
    }

    /// A draft with something in it stays in the sidebar and a new one opens; an empty one of the
    /// same project and group is used again (`useNewThreadHandler`).
    fn begin_draft(&mut self, project: ProjectId, group: Option<Group>, cx: &mut Context<Self>) {
        let open = self.open_draft_home().filter(|(id, home)| {
            home.project == project
                && home.group.as_ref().map(|group| &group.id) == group.as_ref().map(|g| &g.id)
                && !crate::composer::draft_written(id, cx)
        });
        let (id, created_at) = match open {
            Some((id, home)) => (id, home.created_at),
            None => {
                let id = new_id();
                self.seed_draft(&id, &project, cx);
                (id, crate::time::now_ms())
            }
        };
        let home = DraftHome {
            project,
            group,
            created_at,
        };
        self.open_draft(id, home, cx);
    }

    /// A draft like the open one, for what comes after it
    /// (`resolveBackgroundDraftWorkspaceOptions`): on its branch, in no worktree yet.
    fn follow_up_draft(&mut self, cx: &mut Context<Self>) {
        let Some((_, home)) = self.open_draft_home() else {
            return;
        };
        let workspace = self.picks(cx).and_then(|picks| picks.workspace.clone());
        let id = new_id();
        self.seed_draft(&id, &home.project, cx);
        if let Some(workspace) = workspace {
            picks::edit(&id, cx, |picks| {
                picks.workspace = Some(picks::Workspace {
                    worktree_path: None,
                    start_from_origin: workspace.new_worktree && workspace.start_from_origin,
                    ..workspace
                });
            });
        }
        let created_at = crate::time::now_ms();
        self.open_draft(id, DraftHome { created_at, ..home }, cx);
    }

    /// The open draft: its thread to be, and where it starts.
    pub fn open_draft_home(&self) -> Option<(ThreadId, DraftHome)> {
        let Selection::Draft { project, id } = &self.selection else {
            return None;
        };
        let home = DraftHome {
            project: project.clone(),
            group: self.draft_group.clone(),
            created_at: self.draft_created,
        };
        Some((id.clone(), home))
    }

    pub fn open_draft(&mut self, id: ThreadId, home: DraftHome, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.update(cx, |host, cx| host.open_draft(id, home, cx));
            return;
        }
        self.page = Page::Chat;
        self.selection = Selection::Draft {
            project: home.project,
            id,
        };
        self.follow_selection();
        self.draft_group = home.group;
        self.draft_created = home.created_at;
        self.thread.update(cx, ThreadModel::close);
        cx.emit(SelectionChanged);
        cx.notify();
    }

    pub fn start_draft_in_group(
        &mut self,
        project_id: ProjectId,
        group: Group,
        cx: &mut Context<Self>,
    ) {
        self.begin_draft(project_id, Some(group), cx);
    }

    /// Moves threads into a group, or out of theirs (`useSetThreadGroups`). A thread that changed
    /// group since keeps its newer one.
    pub fn set_group(
        &mut self,
        threads: Vec<ThreadId>,
        group: Option<Group>,
        cx: &mut Context<Self>,
    ) {
        let target = group.as_ref().map_or(Value::Null, Group::wire);
        for id in threads {
            let Some(thread) = self.shell.threads.get(&id) else {
                continue;
            };
            let expected = crate::thread_list::group(thread);
            if expected == group {
                continue;
            }
            let fields = json!({
                "group": target,
                "expectedGroup": expected.as_ref().map_or(Value::Null, Group::wire),
            });
            self.thread_command("thread.group.set", &id, fields, cx, |_, error, cx| {
                if let Some(error) = error {
                    // One toast however many threads failed.
                    crate::toast::show(
                        crate::toast::Toast::new(
                            crate::toast::Kind::Error,
                            t("Some threads could not be updated"),
                        )
                        .id("thread-group-failed")
                        .description(error),
                        cx,
                    );
                }
            });
        }
    }

    /// The open thread, or the thread the open draft will become.
    pub fn surface_thread_id(&self) -> Option<ThreadId> {
        match &self.selection {
            Selection::Thread(id) => Some(id.clone()),
            Selection::Draft { id, .. } => Some(id.clone()),
            Selection::None => None,
        }
    }

    /// The providers that are on in the open thread's or draft's project.
    pub fn project_providers(
        &self,
        cx: &App,
    ) -> impl Iterator<Item = &t3_client::t3_protocol::config::ServerProvider> {
        let project = self.current_project(cx);
        self.providers
            .iter()
            .filter(move |provider| self.has_on(provider, project.as_ref()))
    }

    /// Those of them a turn can use.
    pub fn runnable_providers(
        &self,
        cx: &App,
    ) -> impl Iterator<Item = &t3_client::t3_protocol::config::ServerProvider> {
        self.project_providers(cx)
            .filter(|provider| provider.installed && !provider.models.is_empty())
    }

    /// The project for a new thread: the open thread's, else the first listed.
    pub fn current_project(&self, cx: &App) -> Option<ProjectId> {
        match &self.selection {
            Selection::Draft { project, .. } => Some(project.clone()),
            Selection::Thread(id) => self
                .shell
                .threads
                .get(id)
                .map(|thread| thread.project_id.clone())
                .or_else(|| {
                    self.thread
                        .read(cx)
                        .detail
                        .as_ref()
                        .map(|detail| detail.thread.project_id.clone())
                }),
            Selection::None => None,
        }
        .or_else(|| {
            self.shell
                .projects
                .first()
                .map(|project| project.id.clone())
        })
    }

    fn open_thread(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        let client = self.client().cloned();
        let root = self.workspace_root_of_thread(&id);
        let kept_at = self.thread_file(&id);
        let away = !self.is_connected();
        let streams_output = self.supports("commandOutputStreaming");
        self.thread.update(cx, |thread, cx| {
            thread.details.streams_output = streams_output;
            thread.open(id, root, client, None, cx);
            thread.kept_at = kept_at;
            if away {
                thread.show_kept(cx);
            }
        });
    }

    fn workspace_root_of_thread(&self, id: &str) -> String {
        self.shell
            .threads
            .get(id)
            .and_then(|thread| self.project_root(&thread.project_id))
            .unwrap_or_default()
    }

    /// The folder the open thread or draft works in: its worktree, else its project's root.
    pub fn workspace_folder(&self) -> Option<String> {
        let (worktree, project) = match &self.selection {
            Selection::Thread(id) => {
                let thread = self.shell.threads.get(id)?;
                (thread.worktree_path.clone(), &thread.project_id)
            }
            Selection::Draft { project, .. } => match &self.draft_workspace {
                WorkspaceStrategy::ExistingWorktree { worktree_path, .. } => {
                    (Some(worktree_path.clone()), project)
                }
                _ => (None, project),
            },
            Selection::None => return None,
        };
        worktree
            .filter(|path| !path.is_empty())
            .or_else(|| self.project_root(project))
            .filter(|path| !path.is_empty())
    }

    /// The folder the open thread or draft works in, with its project's title.
    pub fn workspace(&self) -> Option<(String, String)> {
        let (worktree, project) = match &self.selection {
            Selection::Thread(id) => {
                let thread = self.shell.threads.get(id)?;
                (thread.worktree_path.clone(), thread.project_id.clone())
            }
            Selection::Draft { project, .. } => (None, project.clone()),
            Selection::None => return None,
        };
        let projects = &self.shell.projects;
        let title = projects.iter().find(|p| p.id == project)?.title.clone();
        let cwd = worktree
            .filter(|path| !path.is_empty())
            .or_else(|| self.project_root(&project))
            .filter(|path| !path.is_empty())?;
        Some((cwd, title))
    }

    pub fn project_root(&self, project_id: &str) -> Option<String> {
        self.shell
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .map(|project| project.workspace_root.clone())
    }

    /// Sends the composer text: a turn on the open thread, or a new thread from a draft. The
    /// composer has already cleared it; a send that fails hands it back ([`DraftRestored`]).
    /// `false` when nothing was sent and the caller should keep the text.
    pub fn send(
        &mut self,
        message: Outgoing,
        model: Option<ModelSelection>,
        intent: Intent,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_send() {
            crate::toast::show(
                crate::toast::Toast::new(
                    crate::toast::Kind::Warning,
                    t("Not connected: message not sent"),
                )
                .description(t(
                    "Reconnecting to the environment. Try again once it is connected.",
                )),
                cx,
            );
            return false;
        }
        self.report(None, cx);
        let selection = self.selection.clone();
        match selection.clone() {
            Selection::Thread(thread_id) => {
                // `useComposerSend`: the model the composer shows, the title seed and the
                // context records the prompt still references ride on every send.
                let (failed, unsent) = (selection.clone(), message.clone());
                let mut dispatch = MessageDispatch::new(thread_id.clone(), message.body());
                dispatch.attachments = message.wire();
                dispatch.model_selection = model.or_else(|| {
                    self.thread
                        .read(cx)
                        .detail
                        .as_ref()
                        .map(|detail| detail.thread.model_selection.clone())
                });
                dispatch.title_seed = Some(crate::chips::title_seed(
                    &message.text,
                    &message.attachments,
                ));
                if let Some(context) = message.context.clone() {
                    dispatch.extra.insert("context".into(), context);
                }
                let compaction = message.compact.then(|| {
                    let mut compaction = MessageDispatch::new(thread_id.clone(), "/compact");
                    compaction.model_selection = dispatch.model_selection.clone();
                    let kind = json!("onReturn");
                    compaction.extra.insert("idleCompaction".into(), kind);
                    compaction
                });
                let delivery = match compaction {
                    Some(_) => queue::Delivery::Queue,
                    None => message.delivery,
                };
                delivery.mark(&mut dispatch, message.fresh);
                if message.fresh {
                    dispatch.extra.insert("freshContext".into(), true.into());
                }
                let provider = dispatch.model_selection.as_ref();
                let mode = self
                    .compatible_runtime_mode(provider.map(|model| model.instance_id.as_str()), cx)
                    .1;
                // Taken now: the turn this starts can move the thread in the list.
                let next = match intent {
                    Intent::Next => Some(self.next_thread(std::slice::from_ref(&thread_id), cx)),
                    Intent::Background => Some(None),
                    Intent::Foreground | Intent::Alternate => None,
                };
                let send = move |this: &mut Self, cx: &mut Context<Self>| {
                    let command = Command::MessageDispatch(dispatch);
                    let finish = move |this: &mut Self, sent: bool, cx: &mut Context<Self>| {
                        if !sent {
                            cx.emit(DraftRestored {
                                selection,
                                message,
                                focus: false,
                            });
                        } else if this.selection == selection
                            && let Some(next) = next
                        {
                            this.go_to(next, cx);
                        }
                    };
                    let Some(compaction) = compaction else {
                        this.dispatch_then(command, cx, finish);
                        return;
                    };
                    let compaction = Command::MessageDispatch(compaction);
                    this.dispatch_then(compaction, cx, move |this, sent, cx| {
                        if sent {
                            this.dispatch_then(command, cx, finish);
                        } else {
                            finish(this, false, cx);
                        }
                    });
                };
                self.settle_next_turn(&thread_id, mode, cx, move |this, error, cx| match error {
                    None => send(this, cx),
                    Some(error) => {
                        if let Selection::Thread(id) = &failed {
                            this.fail(id, error, cx);
                        }
                        cx.emit(DraftRestored {
                            selection: failed,
                            message: unsent,
                            focus: false,
                        });
                    }
                });
                true
            }
            Selection::Draft {
                project: project_id,
                ..
            } => {
                let Some(model) = model else {
                    self.report(Some("Pick a model first.".into()), cx);
                    return false;
                };
                if self.thread.read(cx).busy {
                    return false;
                }
                self.launch(project_id, message, model, intent == Intent::Background, cx);
                true
            }
            Selection::None => false,
        }
    }

    fn launch(
        &mut self,
        project_id: ProjectId,
        message: Outgoing,
        model: ModelSelection,
        background: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((client, epoch)) = self.machine_of_project(&project_id).commands() else {
            return;
        };
        let draft = self.selection.clone();
        let Selection::Draft { id: thread_id, .. } = draft.clone() else {
            return;
        };
        let title = crate::chips::title_seed(&message.text, &message.attachments);
        let mut message_extra = Extra::new();
        if let Some(context) = message.context.clone() {
            message_extra.insert("context".into(), context);
        }
        let launch = ThreadLaunch {
            command_id: new_id(),
            creation_source: Some(CreationSource::Web),
            thread_id: Some(thread_id.clone()),
            project_id,
            title,
            generate_title: Some(true),
            model_selection: model.clone(),
            runtime_mode: self.compatible_runtime_mode(Some(&model.instance_id), cx).1,
            interaction_mode: InteractionMode::Default,
            workspace_strategy: self.draft_workspace.clone(),
            initial_message: Some(InitialMessage {
                message_id: Some(new_id()),
                text: message.body(),
                attachments: message.wire(),
                extra: message_extra,
            }),
            extra: self
                .draft_group
                .as_ref()
                .filter(|_| self.thread_groups())
                .map(|group| ("group".to_owned(), group.wire()))
                .into_iter()
                .collect(),
        };
        let home = self.open_draft_home();
        if background {
            self.follow_up_draft(cx);
        } else {
            self.thread
                .update(cx, |thread, cx| thread.set_busy(true, cx));
        }
        let request = bridge::spawn(resend_after_socket_loss(client, epoch, move |client| {
            let launch = launch.clone();
            async move { client.launch_thread(&launch).await }
        }));
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                if !background {
                    this.thread
                        .update(cx, |thread, cx| thread.set_busy(false, cx));
                }
                match result {
                    // Open the new thread only if the user is still on the draft that made it.
                    Some(Ok(launched)) if this.selection == draft => {
                        picks::forget(&launched.thread_id, cx);
                        this.selection = Selection::Thread(launched.thread_id.clone());
                        let seed = ThreadSnapshot {
                            snapshot_sequence: launched.sequence.unwrap_or_default(),
                            projection: *launched.projection,
                            extra: Extra::new(),
                        };
                        let client = this.client().cloned();
                        let root = this
                            .project_root(&seed.projection.thread.project_id)
                            .unwrap_or_default();
                        this.open_visit = Some(launched.thread_id.clone());
                        let kept_at = this.thread_file(&launched.thread_id);
                        let streams_output = this.supports("commandOutputStreaming");
                        this.thread.update(cx, |thread, cx| {
                            thread.details.streams_output = streams_output;
                            thread.open(launched.thread_id, root, client, Some(seed), cx);
                            thread.kept_at = kept_at;
                        });
                        this.visit_open_thread(cx);
                        cx.emit(SelectionChanged);
                    }
                    Some(Ok(launched)) => {
                        picks::forget(&launched.thread_id, cx);
                        if background {
                            started_in_background(launched.thread_id, cx);
                        }
                    }
                    Some(Err(error)) => {
                        let reason = error.to_string();
                        if let Selection::Draft { id, .. } = &draft {
                            this.fail(id, reason.clone(), cx);
                        }
                        if this.selection != draft
                            && let Some((id, home)) = home
                        {
                            let title = if background {
                                t("Background task failed")
                            } else {
                                t("Could not start thread")
                            };
                            let session = cx.entity();
                            let toast = crate::toast::Toast::new(crate::toast::Kind::Error, title)
                                .description(reason)
                                .action(t("Open draft"), move |cx| {
                                    let (id, home) = (id.clone(), home.clone());
                                    session.update(cx, |this, cx| this.open_draft(id, home, cx));
                                });
                            crate::toast::show(toast, cx);
                        }
                        cx.emit(DraftRestored {
                            selection: draft,
                            message,
                            focus: false,
                        });
                    }
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Whether Stop was pressed for the open thread's live run and hasn't landed yet.
    pub fn is_interrupting(&self, cx: &App) -> bool {
        let Some((run_id, _)) = &self.interrupting else {
            return false;
        };
        self.thread
            .read(cx)
            .detail
            .as_ref()
            .and_then(ThreadDetail::activity_run)
            .is_some_and(|run| &run.id == run_id)
    }

    /// Stops the live run: the newest preparing, starting, running or waiting one
    /// (`interruptThreadTurn`), never a queued follow-up.
    pub fn interrupt(&mut self, cx: &mut Context<Self>) {
        if self.is_interrupting(cx) {
            return;
        }
        let Some((thread_id, run_id)) = self.thread.read(cx).detail.as_ref().and_then(|detail| {
            let run = detail.activity_run()?;
            Some((detail.thread.id.clone(), run.id.clone()))
        }) else {
            return;
        };
        let timeout = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(STOP_PENDING_MAX).await;
            let _ = this.update(cx, |this, cx| {
                this.interrupting = None;
                cx.notify();
            });
        });
        self.interrupting = Some((run_id.clone(), timeout));
        let command = Command::RunInterrupt {
            command_id: new_id(),
            thread_id,
            run_id,
            reason: None,
            hold_queue: Some(true),
        };
        self.dispatch(command, cx, |this, _| this.interrupting = None);
        cx.notify();
    }

    pub fn respond_approval(
        &mut self,
        request_id: String,
        decision: ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.open_thread_id(cx) else {
            return;
        };
        if !self.responding.insert(request_id.clone()) {
            return;
        }
        let respond = RuntimeRequestRespond::approval(thread_id, request_id.clone(), decision);
        self.dispatch(
            Command::RuntimeRequestRespond(respond),
            cx,
            move |this, _| {
                this.responding.remove(&request_id);
            },
        );
        cx.notify();
    }

    pub fn answer(
        &mut self,
        request_id: String,
        answers: Map<String, Value>,
        attachments: Map<String, Value>,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.open_thread_id(cx) else {
            return;
        };
        if !self.responding.insert(request_id.clone()) {
            return;
        }
        let mut respond = RuntimeRequestRespond::answers(thread_id, request_id.clone(), answers);
        if !attachments.is_empty() {
            respond
                .extra
                .insert("attachmentsByQuestionId".into(), attachments.into());
        }
        self.dispatch(
            Command::RuntimeRequestRespond(respond),
            cx,
            move |this, _| {
                this.responding.remove(&request_id);
            },
        );
        cx.notify();
    }

    /// `thread.user-input.dismiss`: puts a question away without an answer.
    pub fn dismiss_question(&mut self, request_id: String, cx: &mut Context<Self>) {
        let Some(thread_id) = self.open_thread_id(cx) else {
            return;
        };
        if !self.responding.insert(request_id.clone()) {
            return;
        }
        let command = Command::ThreadUserInputDismiss {
            command_id: new_id(),
            thread_id,
            request_id: request_id.clone(),
        };
        self.dispatch(command, cx, move |this, _| {
            this.responding.remove(&request_id);
        });
        cx.notify();
    }

    fn open_thread_id(&self, cx: &App) -> Option<ThreadId> {
        self.thread.read(cx).thread_id.clone()
    }

    /// Dispatches `command`, re-sending it after a socket loss; `on_failure` runs (and the error
    /// shows) if it still fails.
    fn dispatch(
        &mut self,
        command: Command,
        cx: &mut Context<Self>,
        on_failure: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        self.dispatch_then(command, cx, |this, sent, cx| {
            if !sent {
                on_failure(this, cx);
            }
        });
    }

    /// `done` learns whether the machine took the command.
    fn dispatch_then(
        &mut self,
        command: Command,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, bool, &mut Context<Self>) + 'static,
    ) {
        let thread = command.thread_id().to_owned();
        let machine = self.machine_of_thread(&thread);
        let Some((client, epoch)) = machine.commands() else {
            done(self, false, cx);
            return;
        };
        let request = bridge::spawn(resend_after_socket_loss(client, epoch, move |client| {
            let command = command.clone();
            async move { client.dispatch(&command).await }
        }));
        cx.spawn(async move |this, cx| {
            let Some(result) = request.await else { return };
            let _ = this.update(cx, |this, cx| {
                let sent = result.is_ok();
                if let Err(error) = result {
                    this.fail(&thread, error.to_string(), cx);
                }
                done(this, sent, cx);
            });
        })
        .detach();
    }

    /// A command the user can take back from the sidebar footer (`showThreadUndoNotice`).
    fn thread_action(
        &mut self,
        kind: &'static str,
        thread_id: ThreadId,
        fields: Value,
        failure: &'static str,
        undo: Option<UndoAction>,
        cx: &mut Context<Self>,
    ) {
        self.thread_command(kind, &thread_id, fields, cx, move |this, error, cx| {
            if let Some(error) = error {
                crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, failure).description(error),
                    cx,
                );
                return;
            }
            if let Some(action) = undo {
                this.show_undo(action, cx);
            }
        });
    }

    fn show_undo(&mut self, action: UndoAction, cx: &mut Context<Self>) {
        // Same action in a row groups ("Settled 2,"); another action starts over.
        let mut actions = match self.undo.take() {
            Some(notice)
                if notice.actions.first().map(std::mem::discriminant)
                    == Some(std::mem::discriminant(&action)) =>
            {
                notice.actions
            }
            _ => Vec::new(),
        };
        actions.push(action);
        let expiry = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(UNDO_FOR).await;
            let _ = this.update(cx, |this, cx| {
                this.undo = None;
                cx.notify();
            });
        });
        self.undo = Some(UndoNotice {
            actions,
            _expiry: expiry,
        });
        self.undo_claims_shortcut = true;
        let summary = self.undo.as_ref().map(UndoNotice::spoken);
        let summary = summary.unwrap_or_default();
        let label = UndoNotice::undo_label(cx);
        let words = tr!("{summary}, {label}", summary, label);
        crate::announce::announce(words, Some("thread-undo-notice"), cx);
        cx.notify();
    }

    /// `discardComposerDraft`, from the thread's sidebar row.
    pub fn discard_draft(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        if let Some((id, home)) = self.open_draft_home()
            && id == thread_id
        {
            // The composer puts the draft away before it can be discarded.
            self.open_draft(
                new_id(),
                DraftHome {
                    group: None,
                    created_at: crate::time::now_ms(),
                    ..home
                },
                cx,
            );
            let session = cx.entity();
            cx.defer(move |cx| session.update(cx, |this, cx| this.discard_draft(thread_id, cx)));
            return;
        }
        if let Some(draft) = crate::composer::SavedDrafts::discard(&thread_id, cx) {
            let draft = Box::new(draft);
            self.show_undo(UndoAction::Discarded { thread_id, draft }, cx);
        }
    }

    /// `undoLatestThreadAction`.
    pub fn undo_thread_action(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(notice) = self.undo.take() else {
            return false;
        };
        crate::announce::announce(notice.undone(), None, cx);
        for action in notice.actions {
            let (kind, thread_id, fields, failure) = match action {
                UndoAction::Settled {
                    thread_id,
                    unsettled_at,
                } => (
                    "thread.unsettle",
                    thread_id,
                    json!({"reason": "user", "restoreUnsettledAt": unsettled_at}),
                    t("Failed to undo settle"),
                ),
                UndoAction::Snoozed { thread_id } => (
                    "thread.unsnooze",
                    thread_id,
                    json!({"reason": "user"}),
                    t("Failed to wake thread"),
                ),
                UndoAction::Archived { thread_id } => (
                    "thread.unarchive",
                    thread_id,
                    json!({}),
                    t("Failed to undo archive"),
                ),
                UndoAction::Unpinned { thread_id, key } => {
                    self.pin_at(thread_id, key, t("Failed to undo unpin"), cx);
                    continue;
                }
                UndoAction::Discarded { thread_id, draft } => {
                    if !crate::composer::SavedDrafts::restore(&thread_id, *draft, cx) {
                        crate::toast::show(
                            crate::toast::Toast::new(
                                crate::toast::Kind::Error,
                                t("Failed to restore draft"),
                            )
                            .description(t("The draft has new content.")),
                            cx,
                        );
                    }
                    continue;
                }
            };
            self.thread_action(kind, thread_id, fields, failure, None, cx);
        }
        cx.notify();
        true
    }

    /// Moves off the open thread when it is among those leaving the list
    /// (`planForwardNavigation`).
    fn leave_if_open(&mut self, leaving: &[ThreadId], cx: &mut Context<Self>) {
        let Selection::Thread(thread_id) = &self.selection else {
            return;
        };
        if !leaving.contains(thread_id) {
            return;
        }
        let next = self.next_thread(leaving, cx);
        self.go_to(next, cx);
    }

    /// Opens a thread, or a new draft beside the open one.
    fn go_to(&mut self, next: Option<ThreadId>, cx: &mut Context<Self>) {
        if let Some(next) = next {
            self.select_thread(next, cx);
        } else if let Some(project) = self.current_project(cx) {
            self.start_draft(project, cx);
        }
    }

    /// The thread the list goes to when the open one leaves it with `leaving`.
    fn next_thread(&self, leaving: &[ThreadId], cx: &mut Context<Self>) -> Option<ThreadId> {
        let Selection::Thread(thread_id) = &self.selection else {
            return None;
        };
        let grouped = self.lists_groups();
        let arrangement = crate::thread_list::Arrangement::current(self, cx);
        let now = crate::time::now_ms();
        let mut shelves = crate::thread_list::Shelves::of(&self.shell, now, &arrangement);
        crate::sidebar::order_in_folders(self, &mut shelves, cx);
        let toggled = grouped.then(|| crate::thread_groups::toggled(cx));
        let hidden = |id: &ThreadId| {
            toggled.as_ref().is_some_and(|toggled| {
                self.shell
                    .threads
                    .get(id)
                    .and_then(crate::thread_list::group)
                    .is_some_and(|group| toggled.contains(&group.id))
            })
        };
        shelves.neighbour(thread_id, leaving, hidden)
    }

    pub fn settle_all(&mut self, threads: Vec<ThreadId>, cx: &mut Context<Self>) {
        self.leave_if_open(&threads, cx);
        for id in threads {
            self.settle(id, cx);
        }
    }

    pub fn settle(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let Some(thread) = self.shell.threads.get(&thread_id) else {
            return;
        };
        if crate::thread_list::is_settled(thread) {
            return;
        }
        let unsettled_at = thread
            .extra
            .get("unsettledAt")
            .cloned()
            .unwrap_or(Value::Null);
        self.leave_if_open(std::slice::from_ref(&thread_id), cx);
        let undo = UndoAction::Settled {
            thread_id: thread_id.clone(),
            unsettled_at,
        };
        self.thread_action(
            "thread.settle",
            thread_id,
            json!({}),
            t("Failed to settle thread"),
            Some(undo),
            cx,
        );
    }

    pub fn unsettle(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.thread_action(
            "thread.unsettle",
            thread_id,
            json!({"reason": "user"}),
            t("Failed to un-settle thread"),
            None,
            cx,
        );
    }

    pub fn snooze_all(&mut self, threads: Vec<ThreadId>, until: &str, cx: &mut Context<Self>) {
        self.leave_if_open(&threads, cx);
        for id in threads {
            self.snooze(id, until.to_owned(), cx);
        }
    }

    pub fn snooze(&mut self, thread_id: ThreadId, until: String, cx: &mut Context<Self>) {
        self.leave_if_open(std::slice::from_ref(&thread_id), cx);
        let undo = UndoAction::Snoozed {
            thread_id: thread_id.clone(),
        };
        self.thread_action(
            "thread.snooze",
            thread_id,
            json!({"snoozedUntil": until}),
            t("Failed to snooze thread"),
            Some(undo),
            cx,
        );
    }

    pub fn unsnooze(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.thread_action(
            "thread.unsnooze",
            thread_id,
            json!({"reason": "user"}),
            t("Failed to wake thread"),
            None,
            cx,
        );
    }

    pub fn archive(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.leave_if_open(std::slice::from_ref(&thread_id), cx);
        let undo = UndoAction::Archived {
            thread_id: thread_id.clone(),
        };
        self.thread_action(
            "thread.archive",
            thread_id,
            json!({}),
            t("Failed to archive thread"),
            Some(undo),
            cx,
        );
    }

    pub fn delete(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.leave_if_open(std::slice::from_ref(&thread_id), cx);
        self.thread_action(
            "thread.delete",
            thread_id,
            json!({}),
            t("Failed to delete thread"),
            None,
            cx,
        );
    }

    /// "New thread on {branch}": a draft in the thread's project on its branch, in its worktree
    /// when it has one.
    pub fn start_draft_on_branch(&mut self, thread_id: &ThreadId, cx: &mut Context<Self>) {
        let Some(thread) = self.shell.threads.get(thread_id) else {
            return;
        };
        let project = thread.project_id.clone();
        let worktree = (thread.worktree_path.clone()).filter(|path| !path.trim().is_empty());
        let branch = thread.branch.clone();
        self.start_draft(project, cx);
        if let Some(branch) = branch {
            self.start_on_branch(branch, worktree, cx);
        }
    }

    /// The open draft starts on this branch, in its worktree if it has one.
    pub fn start_on_branch(
        &mut self,
        branch: String,
        worktree_path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.edit_picks(cx, |picks| {
            picks.workspace = Some(picks::Workspace {
                chosen: Some(branch),
                worktree_path,
                explicit: true,
                ..picks::Workspace::default()
            });
        });
    }

    /// The header's Stop sharing (`closeGuestShare`).
    pub fn stop_guest_share(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let failure = "Failed to stop guest share";
        self.thread_action(
            "thread.guest-share.close",
            thread_id,
            json!({}),
            failure,
            None,
            cx,
        );
    }

    /// Sends a guest's waiting message as a turn, or dismisses it. The server supplies the text.
    pub fn resolve_guest_message(
        &mut self,
        thread_id: ThreadId,
        message_id: &str,
        send: bool,
        cx: &mut Context<Self>,
    ) {
        let failure = "Failed to resolve guest message";
        let (kind, fields) = if send {
            (
                "message.dispatch",
                json!({
                    "messageId": new_id(),
                    "guestMessageId": message_id,
                    "text": "",
                    "attachments": [],
                    "dispatchMode": {"type": "queue_after_active"},
                    "createdBy": "user",
                    "creationSource": "web",
                }),
            )
        } else {
            (
                "thread.guest-message.dismiss",
                json!({"guestMessageId": message_id}),
            )
        };
        self.thread_action(kind, thread_id, fields, failure, None, cx);
    }

    pub fn pin(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let pinned = self
            .shell
            .threads
            .values()
            .filter(|thread| crate::thread_list::is_pinned(thread));
        let key = crate::thread_order::top_pin_key(pinned);
        self.pin_at(thread_id, key, t("Failed to pin thread"), cx);
        crate::announce::announce(t("Pinned 1 thread").to_owned(), None, cx);
    }

    fn pin_at(
        &mut self,
        thread_id: ThreadId,
        key: Option<String>,
        failure: &'static str,
        cx: &mut Context<Self>,
    ) {
        let fields = key.map_or_else(|| json!({}), |key| json!({ "orderKey": key }));
        self.thread_action("thread.pin", thread_id, fields, failure, None, cx);
    }

    pub fn unpin(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let undo = UndoAction::Unpinned {
            key: self
                .shell
                .threads
                .get(&thread_id)
                .and_then(|thread| thread.extra.get("pinOrderKey")?.as_str())
                .map(str::to_owned),
            thread_id: thread_id.clone(),
        };
        self.thread_action(
            "thread.unpin",
            thread_id,
            json!({}),
            t("Failed to unpin thread"),
            Some(undo),
            cx,
        );
    }

    /// The palette's "Restart agent session": detach every provider session
    /// (`stopThreadSession`, which reads them from `orchestration.getThreadProjection`), then
    /// say so and re-probe the provider with `fresh` so skills, plugins and MCP reload.
    pub fn restart_agent_session(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let Some(thread) = self.shell.threads.get(&thread_id) else {
            return;
        };
        let server = thread.server;
        let Some((client, epoch)) = self.machine(server).commands() else {
            return;
        };
        let has_runtime = thread.latest_run_id.is_some();
        let instance_id = thread.provider_instance_id.clone();
        let cwd = thread
            .worktree_path
            .clone()
            .or_else(|| self.project_root(thread.project_id.as_ref()));
        let id = thread_id.clone();
        let request = bridge::spawn(async move {
            if has_runtime {
                let projection: Value = client
                    .call(
                        "orchestration.getThreadProjection",
                        json!({ "threadId": id, "acceptPrunedOffWindowMessages": true,
                                "fields": ["providerSessions"] }),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                let command_id = new_id();
                let sessions = projection["projection"]["providerSessions"]
                    .as_array()
                    .or_else(|| projection["providerSessions"].as_array())
                    .cloned()
                    .unwrap_or_default();
                for session in sessions {
                    let session_id = session["id"].as_str().unwrap_or_default().to_owned();
                    let payload = json!({
                        "type": "provider-session.detach",
                        "commandId": format!("{command_id}:detach:{session_id}"),
                        "threadId": id,
                        "providerSessionId": session_id,
                        "reason": "client-requested",
                    });
                    resend_after_socket_loss(client.clone(), epoch.clone(), move |client| {
                        let payload = payload.clone();
                        async move {
                            client
                                .call::<Value>(
                                    t3_client::t3_protocol::methods::DISPATCH_COMMAND,
                                    payload,
                                )
                                .await
                        }
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                }
            }
            Ok::<_, String>(client)
        });
        cx.spawn(async move |this, cx| {
            let outcome = request
                .await
                .unwrap_or(Err("The request was cancelled.".into()));
            let _ = this.update(cx, |this, cx| match outcome {
                Err(error) => crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, t("Unable to run command"))
                        .description(error),
                    cx,
                ),
                Ok(_) => {
                    crate::toast::show(
                        crate::toast::Toast::new(
                            crate::toast::Kind::Success,
                            t("Agent session will restart"),
                        )
                        .description(t(
                            "Your next message restarts the agent. This conversation is kept.",
                        )),
                        cx,
                    );
                    let Some(cwd) = cwd else {
                        return;
                    };
                    this.rpc_on(
                        server,
                        "server.refreshProviders",
                        json!({ "instanceId": instance_id, "cwd": cwd, "fresh": true }),
                        cx,
                        |_, result, cx| {
                            if let Err(error) = result {
                                crate::toast::show(
                                    crate::toast::Toast::new(
                                        crate::toast::Kind::Error,
                                        t("Unable to run command"),
                                    )
                                    .description(error),
                                    cx,
                                );
                            }
                        },
                    );
                }
            });
        })
        .detach();
    }

    /// A thread command the typed protocol doesn't carry (`thread.settle`, `thread.snooze`, …),
    /// dispatched as the web's JSON payload. `on_done` gets the failure message, if any.
    pub fn thread_command(
        &mut self,
        kind: &str,
        thread_id: &ThreadId,
        fields: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Option<String>, &mut Context<Self>) + 'static,
    ) {
        let mut payload = json!({
            "type": kind,
            "commandId": new_id(),
            "threadId": thread_id,
        });
        if let (Some(payload), Value::Object(fields)) = (payload.as_object_mut(), fields) {
            payload.extend(fields);
        }
        self.command(payload, cx, on_done);
    }

    fn command(
        &mut self,
        payload: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Option<String>, &mut Context<Self>) + 'static,
    ) {
        let thread = payload["threadId"]
            .as_str()
            .or_else(|| payload["sourceThreadId"].as_str());
        let machine = thread.map_or(&**self, |id| self.machine_of_thread(id));
        let Some((client, epoch)) = machine.commands() else {
            self.later(cx, |this, cx| {
                on_done(this, Some(t("Not connected yet.").into()), cx);
            });
            return;
        };
        let request = bridge::spawn(resend_after_socket_loss(client, epoch, move |client| {
            let payload = payload.clone();
            async move {
                client
                    .call::<Value>(t3_client::t3_protocol::methods::DISPATCH_COMMAND, payload)
                    .await
            }
        }));
        cx.spawn(async move |this, cx| {
            let error = match request.await {
                Some(Err(error)) => Some(error.to_string()),
                _ => None,
            };
            let _ = this.update(cx, |this, cx| {
                on_done(this, error, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// `onOpenThread`: a thread this one started, beside it or in its place.
    pub fn open_beside(
        &mut self,
        thread: ThreadId,
        intent: crate::subagents::Intent,
        cx: &mut Context<Self>,
    ) {
        if let Some(host) = &self.host {
            host.update(cx, |host, cx| host.open_beside(thread, intent, cx));
            return;
        }
        cx.emit(crate::subagents::OpenSubagent { thread, intent });
    }

    pub fn show_workflow_run(&mut self, run_id: String, cx: &mut Context<Self>) {
        self.show_workflow_run_on(self.current, run_id, cx);
    }

    pub fn show_workflow_run_on(
        &mut self,
        server: ServerKey,
        run_id: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(host) = &self.host {
            host.update(cx, |host, cx| host.show_workflow_run_on(server, run_id, cx));
            return;
        }
        cx.emit(OpenWorkflowRun(server, run_id));
        self.open_page(Page::Workflows, cx);
    }

    /// `onForkFromRun`: a new thread that starts from what `run` ended with, opened once made.
    pub fn fork_from_run(&mut self, source: ThreadId, run: RunId, cx: &mut Context<Self>) {
        let title = self
            .shell
            .threads
            .get(&source)
            .map(|thread| tr!("{title} fork", title = thread.title));
        let mut fields = json!({"sourcePoint": {"type": "run", "runId": run}});
        if let Some(title) = title {
            fields["title"] = title.into();
        }
        self.fork_to(source, fields, cx, |this, fork, cx| match fork {
            Ok(fork) => this.select_thread(fork, cx),
            Err(error) => crate::toast::show(
                crate::toast::Toast::new(
                    crate::toast::Kind::Error,
                    t("Failed to fork this response."),
                )
                .description(error),
                cx,
            ),
        });
    }

    /// `thread.fork`; `on_done` gets the new thread's id, or why there is none.
    fn fork_to(
        &mut self,
        source: ThreadId,
        fields: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<ThreadId, String>, &mut Context<Self>) + 'static,
    ) {
        let target: ThreadId = new_id();
        let mut payload = json!({
            "type": "thread.fork",
            "commandId": new_id(),
            "createdBy": "user",
            "creationSource": "web",
            "sourceThreadId": source,
            "targetThreadId": target,
        });
        if let (Some(payload), Value::Object(fields)) = (payload.as_object_mut(), fields) {
            payload.extend(fields);
        }
        self.command(payload, cx, move |this, error, cx| {
            on_done(this, error.map_or(Ok(target), Err), cx);
        });
    }

    /// Whether this is a second session on another's connection ([`Self::hosted`]).
    pub fn is_hosted(&self) -> bool {
        self.host.is_some()
    }

    /// A unary call to one machine, with the server's typed error when it answered with one.
    pub fn call_on(
        &self,
        server: ServerKey,
        method: &'static str,
        payload: Value,
    ) -> impl Future<Output = Result<Value, CallFailure>> + use<> {
        let request = self
            .pull_client(server)
            .map(|client| bridge::spawn(async move { client.call(method, payload).await }));
        async move {
            let message = match request {
                None => t("Not connected yet.").to_owned(),
                Some(request) => match request.await {
                    Some(Ok(value)) => return Ok(value),
                    Some(Err(error)) => {
                        return Err(CallFailure {
                            message: error.to_string(),
                            error: match error {
                                CallError::Failed(error) => Some(error),
                                _ => None,
                            },
                        });
                    }
                    None => "The request was cancelled.".to_owned(),
                },
            };
            Err(CallFailure {
                message,
                error: None,
            })
        }
    }

    pub fn send_request(
        &self,
        server: ServerKey,
        method: &'static str,
        payload: Value,
    ) -> impl Future<Output = Result<Value, String>> + use<> {
        let answer = self.call_on(server, method, payload);
        async move { answer.await.map_err(|failure| failure.message) }
    }

    /// A unary call to the current machine, whose answer comes back on the session.
    pub fn rpc(
        &mut self,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<Value, String>, &mut Context<Self>) + 'static,
    ) {
        self.rpc_on(self.current, method, payload, cx, on_done);
    }

    /// `on_done` runs while the session is borrowed: a view that reads the session in it has to
    /// put that off with `cx.defer`.
    pub fn rpc_on(
        &mut self,
        server: ServerKey,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<Value, String>, &mut Context<Self>) + 'static,
    ) {
        let answer = self.send_request(server, method, payload);
        cx.spawn(async move |this, cx| {
            let result = answer.await;
            let _ = this.update(cx, |this, cx| {
                on_done(this, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// `useOpenInPreferredEditor`: the machine's server opens its own path (with an optional
    /// `:line:col`), even when the machine is another one.
    pub fn open_in_editor(&mut self, target: String, cx: &mut Context<Self>) {
        let Some(editor) = self.host_editor(cx) else {
            crate::toast::show(
                crate::toast::Toast::new(crate::toast::Kind::Error, t("Unable to open path"))
                    .description(t("No installed editors found")),
                cx,
            );
            return;
        };
        crate::settings::store::set_client(vec![("lastEditor".into(), Value::from(editor))], cx);
        let payload = serde_json::json!({ "cwd": target, "editor": editor });
        self.open_on_host(payload, t("Unable to open path"), cx);
    }

    /// Answers a call that failed at once after its caller is done: the caller is still borrowed.
    fn later(
        &self,
        cx: &mut Context<Self>,
        answer: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = this.update(cx, answer);
        });
    }

    /// The first item of a machine's stream (a subscription's snapshot), then unsubscribes.
    pub fn stream_first_on(
        &mut self,
        server: ServerKey,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<Value, String>, &mut Context<Self>) + 'static,
    ) {
        let Some(client) = self.machine(server).client().cloned() else {
            self.later(cx, |this, cx| {
                on_done(this, Err(t("Not connected yet.").into()), cx);
            });
            return;
        };
        let request = bridge::spawn(async move {
            let mut stream = client
                .stream::<Value>(method, payload)
                .map_err(|error| error.to_string())?;
            loop {
                match stream.next().await {
                    Some(Ok(StreamEvent::Item(value))) => return Ok(value),
                    Some(Ok(StreamEvent::Resubscribed)) => {}
                    Some(Err(error)) => return Err(error.to_string()),
                    None => return Err("The stream ended.".to_owned()),
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = request
                .await
                .unwrap_or_else(|| Err("The request was cancelled.".into()));
            let _ = this.update(cx, |this, cx| {
                on_done(this, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens a project the way the palette's project rows do: its latest thread that isn't
    /// settled, else a new draft in it.
    pub fn open_project(&mut self, project: ProjectId, cx: &mut Context<Self>) {
        let latest = self
            .shell
            .threads
            .values()
            .filter(|thread| {
                thread.project_id == project
                    && crate::palette::searchable(thread)
                    && thread.settled_override.as_deref() != Some("settled")
            })
            .max_by_key(|thread| crate::palette::recent_use(thread))
            .map(|thread| thread.id.clone());
        match latest {
            Some(thread) => self.select_thread(thread, cx),
            None => self.start_draft(project, cx),
        }
    }

    /// `addProjectForEnvironment`: a folder that is already a project opens it; else
    /// `project.create` (making the folder when it is missing) and a new thread in it.
    pub fn add_project(&mut self, server: ServerKey, path: String, cx: &mut Context<Self>) {
        let existing = self
            .shell
            .projects
            .iter()
            .find(|project| {
                project.server == server && project.workspace_root.trim_end_matches('/') == path
            })
            .map(|project| project.id.clone());
        if let Some(project) = existing {
            self.open_project(project, cx);
            return;
        }
        let project_id = new_id();
        let payload = json!({
            "type": "project.create",
            "commandId": new_id(),
            "projectId": project_id,
            "title": crate::add_project::title_from_path(&path),
            "workspaceRoot": path,
            "createWorkspaceRootIfMissing": true,
            "defaultModelSelection": null,
        });
        self.rpc_on(
            server,
            "projects.mutate",
            payload,
            cx,
            move |this, result, cx| match result {
                Ok(_) => this.start_draft_on(server, project_id, cx),
                Err(error) => crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, t("Failed to add project"))
                        .description(error),
                    cx,
                ),
            },
        );
    }

    /// Reads the live state of each listed thread's first linked issue once (`issues.detail`).
    pub fn fetch_issue_states(&mut self, cx: &mut Context<Self>) {
        let threads = self.shell.threads.values();
        let wanted: Vec<(ServerKey, Value)> = threads
            .filter_map(|thread| Some((thread.server, linked_issues(thread).first()?.clone())))
            .filter(|(_, link)| !self.issue_states.contains_key(&issue_key(link)))
            .collect();
        for (server, link) in wanted {
            let Some(client) = self.machine(server).client().cloned() else {
                continue;
            };
            let key = issue_key(&link);
            self.issue_states.insert(key.clone(), None);
            let input = serde_json::json!({
                "projectId": link["projectId"],
                "tracker": link["tracker"],
                "host": link["host"],
                "scope": link["scope"],
                "key": link["key"],
            });
            let request =
                bridge::spawn(async move { client.call::<Value>("issues.detail", input).await });
            cx.spawn(async move |this, cx| {
                if let Some(Ok(detail)) = request.await {
                    let _ = this.update(cx, |this, cx| {
                        this.issue_states.insert(key, Some(detail["state"].clone()));
                        cx.notify();
                    });
                }
            })
            .detach();
        }
    }

    /// `ThreadLinkedIssueBadgeControl`: the glyph, its ink and the key, or the count of several.
    pub fn running_terminals(&self) -> &HashMap<ThreadId, Vec<String>> {
        &self.running_terminals
    }

    pub fn set_running_terminals(
        &mut self,
        running: HashMap<ThreadId, Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        self.running_terminals = running;
        // The sidebar draws again only when a version moves.
        self.config_version += 1;
        cx.notify();
    }

    pub fn issue_badge(
        &self,
        thread: &ThreadShell,
        theme: &crate::theme::Theme,
    ) -> Option<(&'static str, gpui_kit::Hsla, String)> {
        let issues = linked_issues(thread);
        let first = issues.first()?;
        let state = self.issue_states.get(&issue_key(first)).cloned().flatten();
        let (glyph, tone) = match &state {
            Some(state) => crate::issues::state_glyph(state, theme),
            None => ("circle-dot", theme.muted_foreground),
        };
        let text = if issues.len() == 1 {
            let key = first["displayKey"].as_str().unwrap_or_default().trim();
            key.trim_start_matches('#').to_owned()
        } else {
            format!("+{}", issues.len())
        };
        Some((glyph, tone, text))
    }

    /// A linked issue's last seen state.
    pub fn issue_state(&self, link: &Value) -> Option<&Value> {
        self.issue_states.get(&issue_key(link))?.as_ref()
    }

    /// `resolveThreadPullRequestBadge`: what stands for a thread's pull requests. `live` also
    /// counts answers seen this session, and the branch's own pull request without links.
    pub fn pr_badge(
        &self,
        thread: &ThreadShell,
        live: bool,
        theme: &crate::theme::Theme,
    ) -> Option<PrBadge> {
        use crate::branch_toolbar::pr_state_glyph;
        let seen = |link: &Value| {
            let url = link["url"].as_str().filter(|_| live)?;
            self.observed_prs.get(url)
        };
        let mut links: Vec<&Value> = crate::pr_detail::links(thread).collect();
        if links.is_empty() {
            let branch = thread.extra.get("branchPullRequest");
            links.extend(branch.filter(|pr| seen(pr).is_some()));
        }
        let state = |link: &Value| self.pr_state(link, live);
        let first = *links.first()?;
        if links.len() == 1 {
            let (glyph, tone) = match state(first) {
                Some(state) => pr_state_glyph(&state, theme),
                None => (pr_state_glyph("open", theme).0, theme.muted_foreground),
            };
            return Some(PrBadge {
                glyph,
                tone,
                text: first["number"].as_u64().unwrap_or_default().to_string(),
                url: first["url"].as_str().map(str::to_owned),
            });
        }
        let states: Vec<String> = (links.iter())
            .map(|link| state(link).unwrap_or_else(|| "open".into()))
            .collect();
        let all = |state: &str| states.iter().all(|held| held == state);
        let overall = if all("draft") {
            "draft"
        } else if states
            .iter()
            .any(|state| state == "open" || state == "draft")
        {
            "open"
        } else if all("merged") {
            "merged"
        } else {
            "closed"
        };
        let (glyph, tone) = pr_state_glyph(overall, theme);
        let stack = crate::linked_items::is_one_chain(&links);
        Some(PrBadge {
            glyph: if stack { "layers" } else { glyph },
            tone,
            text: if stack {
                links.len().to_string()
            } else {
                format!("+{}", links.len())
            },
            url: None,
        })
    }

    /// `ThreadRowLeadingStatus`: the current pull request's state, muted until it is known.
    pub fn current_pr_mark(
        &self,
        thread: &ThreadShell,
        theme: &crate::theme::Theme,
    ) -> Option<(&'static str, gpui_kit::Hsla)> {
        let Some(link) = crate::pr_detail::current_link(thread) else {
            return self
                .pr_badge(thread, true, theme)
                .map(|pr| (pr.glyph, pr.tone));
        };
        let state = self.pr_state(link, true);
        Some(match state {
            Some(state) => crate::branch_toolbar::pr_state_glyph(&state, theme),
            None => ("git-pull-request", theme.muted_foreground),
        })
    }

    /// A linked pull request's state; an answer seen this session (`live`) wins over the
    /// link's snapshot.
    fn pr_state(&self, link: &Value, live: bool) -> Option<String> {
        let seen = link["url"].as_str().filter(|_| live);
        let seen = seen.and_then(|url| self.observed_prs.get(url));
        let snapshot = &link["snapshot"];
        let state = seen.map(|seen| seen.state.clone());
        let state = state.or_else(|| snapshot["state"].as_str().map(str::to_owned))?;
        let draft = seen.and_then(|seen| seen.is_draft);
        let draft = draft.or_else(|| snapshot["isDraft"].as_bool()) == Some(true);
        Some(if draft && state == "open" {
            "draft".to_owned()
        } else {
            state
        })
    }

    /// Records a pull request answer (`{url, state, isDraft}`); repaints only on a change.
    pub fn observe_pr(&mut self, pr: &Value, cx: &mut Context<Self>) {
        let (Some(url), Some(state)) = (pr["url"].as_str(), pr["state"].as_str()) else {
            return;
        };
        let observation = PrObservation {
            state: state.to_owned(),
            is_draft: pr["isDraft"].as_bool(),
        };
        if self.observed_prs.get(url) != Some(&observation) {
            self.observed_prs.insert(url.to_owned(), observation);
            cx.notify();
        }
    }

    /// `projectFaviconUrlAtom`: a signed `project-favicon` URL per project, then its bytes. A
    /// URL ending in `project-favicon-missing` means the project has none (the monogram stays).
    fn load_favicons(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<(ServerKey, String, Value)> = self
            .pickable_projects()
            .map(|project| (crate::project_icon::favicon_key(project), project))
            .filter(|(key, _)| {
                !crate::project_icon::favicon_known(key) && !self.favicon_loading.contains(key)
            })
            .map(|(key, project)| {
                let mut resource =
                    json!({"_tag": "project-favicon", "cwd": project.workspace_root});
                if let Some(path) = project.extra.get("faviconPath").and_then(Value::as_str) {
                    resource["path"] = json!(path);
                }
                (project.server, key, json!({ "resource": resource }))
            })
            .collect();
        self.fetch_favicons(wanted, cx);
    }

    /// Images of a project's folder, small, for the picker of its icon.
    pub fn load_pictures(
        &mut self,
        server: ServerKey,
        cwd: &str,
        paths: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let wanted = paths
            .into_iter()
            .filter(|(key, _)| !self.favicon_loading.contains(key))
            .map(|(key, path)| {
                let resource = json!({"_tag": "draft-workspace-file", "cwd": cwd, "path": path});
                (server, key, json!({ "resource": resource }))
            })
            .collect();
        self.fetch_favicons(wanted, cx);
    }

    fn fetch_favicons(&mut self, wanted: Vec<(ServerKey, String, Value)>, cx: &mut Context<Self>) {
        for (server, key, payload) in wanted {
            let Some((base, token)) = self.machine(server).media().cloned() else {
                continue;
            };
            self.favicon_loading.insert(key.clone());
            self.rpc_on(
                server,
                "assets.createUrl",
                payload,
                cx,
                move |this, result, cx| {
                    let url = result
                        .ok()
                        .and_then(|value| value["relativeUrl"].as_str().map(str::to_owned));
                    let Some(url) = url.filter(|url| {
                        let path = url.split(['?', '#']).next().unwrap_or_default();
                        !path.ends_with("/project-favicon-missing")
                    }) else {
                        this.favicon_loading.remove(&key);
                        crate::project_icon::set_favicon(key, None);
                        return;
                    };
                    let Ok(url) = base.join(&url) else {
                        this.favicon_loading.remove(&key);
                        return;
                    };
                    let fetch = bridge::spawn(async move {
                        let response = t3_client::http::client()
                            .get(url)
                            .bearer_auth(token)
                            .send()
                            .await
                            .ok()?;
                        if !response.status().is_success() {
                            return None;
                        }
                        let bytes = response.bytes().await.ok()?.to_vec();
                        let format = favicon_format(&bytes)?;
                        let aspect = favicon_aspect(&bytes).unwrap_or(1.);
                        Some(crate::project_icon::Favicon {
                            image: std::sync::Arc::new(gpui_kit::Image::from_bytes(format, bytes)),
                            aspect,
                        })
                    });
                    cx.spawn(async move |this, cx| {
                        let image = fetch.await.flatten();
                        let _ = this.update(cx, |this, cx| {
                            this.favicon_loading.remove(&key);
                            crate::project_icon::set_favicon(key, image);
                            this.shell_version += 1;
                            cx.notify();
                        });
                    })
                    .detach();
                },
            );
        }
    }

    /// The projects "New thread in..." offers: every project but "No project".
    pub fn pickable_projects(
        &self,
    ) -> impl Iterator<Item = &t3_client::t3_protocol::shell::ProjectShell> {
        self.shell
            .projects
            .iter()
            .filter(|project| !self.is_scratch(project))
    }

    /// The "No project" project of its machine.
    pub fn is_scratch(&self, project: &t3_client::t3_protocol::shell::ProjectShell) -> bool {
        self.machine(project.server).is_scratch_project(project)
    }

    /// `useScratchProject`: `projects.ensureScratch` finds or creates the "No project" project,
    /// then the draft moves to it.
    pub fn start_scratch(&mut self, cx: &mut Context<Self>) {
        self.rpc(
            "projects.ensureScratch",
            json!({}),
            cx,
            |this, result, cx| match result {
                Ok(value) => {
                    if let Some(project) = value["projectId"].as_str() {
                        this.start_draft(ProjectId::from(project.to_owned()), cx);
                    }
                }
                Err(error) => crate::toast::show(
                    crate::toast::Toast::new(
                        crate::toast::Kind::Error,
                        t("Could not start without a project"),
                    )
                    .description(error),
                    cx,
                ),
            },
        );
    }

    /// `useNewProject`: `projects.createNew` makes the folder, its repository and first
    /// commit; then a new thread opens in it.
    pub fn create_new_project(
        &mut self,
        server: ServerKey,
        name: String,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, bool, &mut Context<Self>) + 'static,
    ) {
        let payload = json!({ "name": name });
        self.rpc_on(
            server,
            "projects.createNew",
            payload,
            cx,
            move |this, result, cx| {
                let value = match result {
                    Ok(value) => value,
                    Err(error) => {
                        crate::toast::show(
                            crate::toast::Toast::new(
                                crate::toast::Kind::Error,
                                t("Could not create the project"),
                            )
                            .description(error),
                            cx,
                        );
                        on_done(this, false, cx);
                        return;
                    }
                };
                let root = value["workspaceRoot"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let toast = match value["commitError"].as_str() {
                    None => crate::toast::Toast::new(
                        crate::toast::Kind::Success,
                        tr!("Created {name}", name),
                    )
                    .description(root),
                    Some(error) => crate::toast::Toast::new(
                        crate::toast::Kind::Warning,
                        tr!("Created {name} without a first commit", name),
                    )
                    .description(tr!(
                        "{error} The project is in {path}.",
                        error,
                        path = root
                    )),
                };
                crate::toast::show(toast, cx);
                if let Some(project) = value["projectId"].as_str() {
                    this.start_draft_on(server, project.to_owned(), cx);
                }
                on_done(this, true, cx);
            },
        );
    }

    pub fn is_favorite(&self, provider: &str, model: &str) -> bool {
        self.favorites
            .iter()
            .any(|(p, m)| p == provider && m == model)
    }

    /// `useToggleEnvironmentModelFavorite`: sends the desired state (not a toggle) so two
    /// clients starring at once don't cancel out. Shown at once; the server's
    /// `settingsUpdated` then confirms it, or a failure puts it back.
    pub fn toggle_favorite(&mut self, provider: &str, model: &str, cx: &mut Context<Self>) {
        let server = self.current;
        let Some(client) = self.client().cloned() else {
            return;
        };
        let favorite = !self.is_favorite(provider, model);
        let entry = (provider.to_owned(), model.to_owned());
        if favorite {
            self.favorites.push(entry.clone());
        } else {
            self.favorites.retain(|existing| *existing != entry);
        }
        self.config_version += 1;
        cx.notify();
        let input = json!({ "patch": { "setModelFavorites": [
            { "provider": provider, "model": model, "favorite": favorite }
        ] } });
        let request =
            bridge::spawn(
                async move { client.call::<Value>("server.updateSettings", input).await },
            );
        cx.spawn(async move |this, cx| {
            if matches!(request.await, Some(Ok(_))) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let favorites = &mut this.machine_mut(server).favorites;
                if favorite {
                    favorites.retain(|existing| *existing != entry);
                } else if !favorites.contains(&entry) {
                    favorites.push(entry);
                }
                this.config_version += 1;
                cx.notify();
                crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, t("Favorites not saved")),
                    cx,
                );
            });
        })
        .detach();
    }
}

/// `resendAfterSocketLoss` (`client-runtime/src/operations/commands.ts`): the socket can drop
/// after the server took a command but before it answered, so a command lost with its socket
/// waits for the reconnect and goes again with the same command id, which the server answers
/// from its receipt. Ends early when the session disconnects (`epoch` drops).
async fn resend_after_socket_loss<T, F, Fut>(
    client: Client,
    mut epoch: watch::Receiver<()>,
    attempt: F,
) -> Result<T, CallError>
where
    F: Fn(Client) -> Fut,
    Fut: Future<Output = Result<T, CallError>>,
{
    let mut status = client.status();
    let mut resends = 0;
    loop {
        status.borrow_and_update();
        match attempt(client.clone()).await {
            Err(CallError::Disconnected) if resends < MAX_LOST_TRANSPORT_RESENDS => {
                resends += 1;
                loop {
                    tokio::select! {
                        changed = status.changed() => if changed.is_err() {
                            return Err(CallError::Disconnected);
                        },
                        _ = epoch.changed() => return Err(CallError::Disconnected),
                    }
                    match *status.borrow_and_update() {
                        ConnectionStatus::Connected { .. } => break,
                        ConnectionStatus::Closed | ConnectionStatus::Blocked(_) => {
                            return Err(CallError::Disconnected);
                        }
                        ConnectionStatus::Connecting | ConnectionStatus::Reconnecting { .. } => {}
                    }
                }
            }
            result => return result,
        }
    }
}

/// The open thread: its live detail, the derived timeline rows and the list state.
pub struct ThreadModel {
    pub thread_id: Option<ThreadId>,
    pub detail: Option<ThreadDetail>,
    /// Counts changes to anything but the rows' text.
    pub facts: u64,
    /// What the list shows, derived from `detail`.
    pub timeline: Timeline,
    /// Expanded folds, work groups and entries, by key.
    pub expanded: HashSet<String>,
    /// How tall the prompts are in full, by their key in `expanded`.
    pub sent_heights: Rc<RefCell<HashMap<String, f32>>>,
    /// What the open entries fetched.
    pub details: Details,
    /// The folder the thread works in: its worktree, else its project's root.
    pub workspace_root: String,
    project_root: String,
    pub list: ListState,
    pub error: Option<SharedString>,
    /// A message to scroll to once the thread is in.
    wanted: Option<String>,
    /// A launch is in flight.
    pub busy: bool,
    client: Option<Client>,
    pump: Option<Pump>,
    task: Option<Task<()>>,
    /// Reads the thread's copy on disk, shown while its machine is away.
    kept: Option<Task<()>>,
    /// The last applied sequence, for resuming after a socket loss.
    resume: ResumeCursor,
    /// Text deltas that didn't line up with the held text, for this thread.
    delta_mismatches: u8,
    /// Repaints what counts seconds once a second, only while something is at work.
    ticker: Option<Task<()>>,
    pub end: crate::thread_end::State,
    pub setup: crate::worktree_setup::State,
    /// The thread's file in the machine's cache.
    kept_at: Option<std::path::PathBuf>,
    /// Writes that file a while after a change; set while one waits.
    keep: Option<Task<()>>,
    /// What counts seconds was drawn since the last tick. A thread hidden behind another screen
    /// doesn't draw it, so its ticks repaint nothing.
    pub working_drawn: std::cell::Cell<bool>,
}

impl ThreadModel {
    fn new() -> Self {
        Self {
            thread_id: None,
            detail: None,
            facts: 0,
            timeline: Timeline::default(),
            expanded: HashSet::new(),
            sent_heights: Rc::default(),
            details: Details::default(),
            workspace_root: String::new(),
            project_root: String::new(),
            list: new_list_state(0),
            error: None,
            wanted: None,
            busy: false,
            client: None,
            pump: None,
            task: None,
            kept: None,
            resume: ResumeCursor::default(),
            delta_mismatches: 0,
            ticker: None,
            kept_at: None,
            keep: None,
            working_drawn: std::cell::Cell::new(false),
            end: crate::thread_end::State::default(),
            setup: crate::worktree_setup::State::default(),
        }
    }

    pub fn rows(&self) -> &[Row] {
        &self.timeline.rows
    }

    fn set_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        self.busy = busy;
        cx.notify();
    }

    /// Writes the changes that are waiting; for when the app quits.
    fn keep_now(&mut self) {
        if self.keep.take().is_some()
            && let (Some(path), Some(detail)) = (&self.kept_at, &self.detail)
        {
            cache::write_thread(path, detail.clone().into_snapshot());
        }
    }

    fn keep_soon(&mut self, cx: &mut Context<Self>) {
        if self.keep.is_some() || self.kept_at.is_none() {
            return;
        }
        self.keep = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(cache::WRITE_DELAY).await;
            let kept = this.update(cx, |this, _| {
                if let Some(waiting) = this.keep.take() {
                    waiting.detach();
                }
                Some((this.kept_at.clone()?, this.detail.clone()?))
            });
            if let Ok(Some((path, detail))) = kept {
                cx.background_spawn(async move {
                    cache::write_thread(&path, detail.into_snapshot());
                })
                .await;
            }
        }));
    }

    /// The thread as it was when last open, until its machine answers.
    fn show_kept(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.kept_at.clone().filter(|_| self.detail.is_none()) else {
            return;
        };
        let read = cx.background_spawn(async move { cache::read_thread(&path) });
        // Not in `task`: that one waits for the machine to come back.
        self.kept = Some(cx.spawn(async move |this, cx| {
            let Some(kept) = read.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.detail.is_some() {
                    return;
                }
                this.detail = Some(ThreadDetail::from_snapshot(kept));
                this.facts += 1;
                this.rederive(None, true, cx);
                cx.notify();
            });
        }));
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if self.keep.take().is_some()
            && let (Some(path), Some(detail)) = (self.kept_at.take(), self.detail.take())
        {
            cx.background_spawn(async move {
                cache::write_thread(&path, detail.into_snapshot());
            })
            .detach();
        }
        self.kept_at = None;
        self.pump = None;
        self.task = None;
        self.kept = None;
        self.ticker = None;
        self.end = crate::thread_end::State::default();
        self.client = None;
        self.thread_id = None;
        self.detail = None;
        self.facts += 1;
        self.timeline = Timeline::default();
        self.expanded.clear();
        self.details.clear();
        self.error = None;
        self.wanted = None;
        self.list = new_list_state(0);
        cx.notify();
    }

    /// Follows `id`, showing `seed` (a launch result) until the stream's snapshot arrives.
    fn open(
        &mut self,
        id: ThreadId,
        project_root: String,
        client: Option<Client>,
        seed: Option<ThreadSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if self.thread_id.as_ref() != Some(&id) {
            self.delta_mismatches = 0;
        } else if self.client.is_none() && self.detail.is_some() && seed.is_none() {
            // The kept copy stays up until the snapshot replaces it.
            self.client = client;
            self.subscribe(cx);
            return;
        }
        self.close(cx);
        self.thread_id = Some(id);
        self.workspace_root.clone_from(&project_root);
        self.project_root = project_root;
        self.client = client;
        if let Some(seed) = seed {
            self.detail = Some(ThreadDetail::from_snapshot(seed));
            self.rederive(None, true, cx);
        }
        self.subscribe(cx);
        cx.notify();
    }

    /// (Re)subscribes to the open thread. A fresh subscription always starts with a snapshot; the
    /// held rows stay up until it replaces them.
    fn subscribe(&mut self, cx: &mut Context<Self>) {
        self.pump = None;
        self.task = None;
        let (Some(id), Some(client)) = (&self.thread_id, &self.client) else {
            return;
        };
        self.resume = ResumeCursor::default();
        let options = ThreadSubscribeOptions {
            text_deltas: self.delta_mismatches < MAX_DELTA_MISMATCHES,
            resume: Some(self.resume.clone()),
        };
        match client.subscribe_thread_with(id, options) {
            Ok(subscription) => {
                let (pump, mut batches) = bridge::pump(subscription);
                self.pump = Some(pump);
                self.task = Some(cx.spawn(async move |this, cx| {
                    while let Some(batch) = batches.recv().await {
                        if this.update(cx, |this, cx| this.apply(batch, cx)).is_err() {
                            break;
                        }
                    }
                }));
            }
            Err(error) => self.error = Some(error.to_string().into()),
        }
    }

    fn apply(&mut self, batch: Batch<ThreadStreamItem>, cx: &mut Context<Self>) {
        let mut change = ThreadChange::default();
        let mut snapshot = false;
        let mut resync = false;
        for event in batch {
            match event {
                Ok(StreamEvent::Item(item)) => {
                    snapshot |= matches!(item, ThreadStreamItem::Snapshot(_));
                    match (&mut self.detail, item) {
                        (detail @ None, ThreadStreamItem::Snapshot(item)) => {
                            *detail = Some(ThreadDetail::from_snapshot(*item));
                        }
                        (Some(detail), item) => match detail.apply(item) {
                            Ok(next) => change.merge(next),
                            // Only a text delta can be off the held text.
                            Err(NeedsResync) => {
                                self.delta_mismatches = self.delta_mismatches.saturating_add(1);
                                resync = true;
                                break;
                            }
                        },
                        (None, _) => {}
                    }
                }
                Ok(StreamEvent::Resubscribed) => {}
                // An item we can't read leaves the thread behind the server: start over from a
                // snapshot (`threads.ts` forces one after a decode defect).
                Err(CallError::Decode(_)) => {
                    resync = true;
                    break;
                }
                Err(error) => {
                    self.error = Some(error.to_string().into());
                    change.meta = true;
                }
            }
        }
        if resync {
            self.subscribe(cx);
        } else if let Some(detail) = &self.detail {
            self.resume.set(detail.cursor);
        }
        if snapshot || change.meta {
            self.facts += 1;
        }
        if snapshot || change.meta || change.rows != RowsChange::None {
            self.keep_soon(cx);
        }
        if snapshot {
            self.rederive(None, true, cx);
        } else if change.meta || change.rows == RowsChange::Reset {
            self.rederive(None, false, cx);
        } else if let RowsChange::Splice { old, .. } = &change.rows {
            self.rederive(Some(old.start), false, cx);
        } else {
            return;
        }
        cx.notify();
    }

    /// Re-derives the rows from detail row `from` on (everything when `None`) and splices only
    /// the ones that changed into the list; `reset` re-measures every row (a new snapshot).
    fn rederive(&mut self, from: Option<usize>, reset: bool, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else {
            return;
        };
        let worktree = detail.thread.worktree_path.as_ref();
        let root = worktree.unwrap_or(&self.project_root);
        if self.workspace_root != *root {
            self.workspace_root.clone_from(root);
        }
        let before = self.timeline.rows.len();
        let splice = self.timeline.update(
            detail,
            &timeline::Context {
                expanded: &self.expanded,
                tool_calls: crate::prefs::tool_calls(),
            },
            from,
        );
        if reset || self.list.item_count() != before {
            self.list.reset(self.timeline.rows.len());
        } else if let Some((old, new_len)) = splice {
            self.list.splice(old, new_len);
        }
        if !self.expanded.is_empty() {
            self.details
                .follow(detail, &self.timeline.rows, self.client.as_ref(), cx);
        }
        self.ensure_ticker(cx);
        let client = self.client.clone();
        self.follow_setup(client.as_ref(), cx);
        if let Some(message) = self.wanted.take() {
            self.show_message(message, cx);
        }
    }

    /// Scrolls to a row, a little under the top (`TIMELINE_MINIMAP_TARGET_OFFSET`).
    pub fn scroll_to_row(&mut self, row: usize, cx: &mut Context<Self>) {
        self.list.scroll_to(ListOffset {
            item_ix: row,
            offset_in_item: px(0.),
        });
        self.list.scroll_by(dp(-24.));
        cx.notify();
    }

    /// Scrolls to a message, opening the fold it is in.
    fn show_message(&mut self, message: String, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else {
            self.wanted = Some(message);
            return;
        };
        let Some(item) = detail.rows.iter().position(|row| match &row.item.body {
            TurnItemBody::UserMessage { message_id, .. }
            | TurnItemBody::AssistantMessage { message_id, .. } => *message_id == message,
            _ => false,
        }) else {
            return;
        };
        let place = |rows: &[Row]| {
            rows.iter()
                .position(|row| matches!(row, Row::User(at) | Row::Assistant(at) if *at == item))
        };
        if place(self.rows()).is_none()
            && let Some(fold) = self.timeline.fold_over(item).map(str::to_owned)
        {
            self.toggle(fold, cx);
        }
        if let Some(row) = place(self.rows()) {
            self.scroll_to_row(row, cx);
        }
    }

    /// An entry's detail changed under it.
    pub fn redraw_item(&mut self, item: &str, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else { return };
        let is_item = |at: &usize| detail.rows[*at].item.base.id == item;
        let row = self.timeline.rows.iter().position(|row| match row {
            Row::Entry { item, .. } | Row::User(item) => is_item(item),
            Row::Group { group, .. }
            | Row::Live { group, .. }
            | Row::Thinking {
                group: Some(group), ..
            } => group.open && group.entries.iter().any(is_item),
            _ => false,
        });
        if let Some(row) = row {
            self.list.remeasure_items(row..row + 1);
            cx.notify();
        }
    }

    /// Opens or closes a fold, a work group or an entry.
    pub fn toggle(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.expanded.remove(&key) {
            self.expanded.insert(key);
        }
        self.rederive(None, false, cx);
        if self.expanded.is_empty() {
            self.details.clear();
        }
        cx.notify();
    }

    /// Whether the machine sends a command's output while it runs, which it may say late.
    fn stream_output(&mut self, streams: bool, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.details.streams_output, streams) != streams {
            self.rederive(None, false, cx);
            cx.notify();
        }
    }

    /// Something in the timeline counts seconds: the live run, or a subagent at work.
    fn keeps_time(&self) -> bool {
        self.detail.as_ref().is_some_and(|detail| {
            detail.activity_run().is_some()
                || (detail.subagents.iter().any(|agent| {
                    let status = agent["status"].as_str().unwrap_or("");
                    crate::subagents::logic::is_active(status)
                }) && self
                    .timeline
                    .rows
                    .iter()
                    .any(|row| matches!(row, Row::Subagents { .. })))
        })
    }

    /// What follows the last row changed its height.
    pub fn resized_end(&self) {
        if let Some(last) = self.list.item_count().checked_sub(1) {
            self.list.remeasure_items(last..last + 1);
        }
    }

    fn ensure_ticker(&mut self, cx: &mut Context<Self>) {
        if !self.keeps_time() {
            self.ticker = None;
            return;
        }
        if self.ticker.is_some() {
            return;
        }
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(crate::time::until_next(1_000))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        if !this.keeps_time() {
                            // Let `ensure_ticker` start a new one when a run goes live again.
                            this.ticker = None;
                            return false;
                        }
                        if this.working_drawn.take() {
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }
}

/// The timeline follows the newest row until the user scrolls up.
fn new_list_state(count: usize) -> ListState {
    let state = ListState::new(count, ListAlignment::Top, dp(800.));
    state.set_follow_mode(FollowMode::Tail);
    state
}

/// `showThreadUndoNotice`'s 5 s window.
const UNDO_FOR: Duration = Duration::from_secs(5);

pub enum UndoAction {
    Settled {
        thread_id: ThreadId,
        /// The Active anchor the settle cleared, restored by the undo.
        unsettled_at: Value,
    },
    Snoozed {
        thread_id: ThreadId,
    },
    Archived {
        thread_id: ThreadId,
    },
    Unpinned {
        thread_id: ThreadId,
        key: Option<String>,
    },
    Discarded {
        thread_id: ThreadId,
        draft: Box<crate::composer::SavedDraft>,
    },
}

pub struct UndoNotice {
    pub actions: Vec<UndoAction>,
    _expiry: Task<()>,
}

impl UndoNotice {
    /// `SHORT_SUMMARY`: "Settled," or "Settled 2,".
    pub fn summary(&self) -> String {
        let count = self.actions.len();
        match self.actions.first() {
            Some(UndoAction::Settled { .. }) => tr!("Settled {count},", count),
            Some(UndoAction::Snoozed { .. }) => tr!("Snoozed {count},", count),
            Some(UndoAction::Archived { .. }) => tr!("Archived {count},", count),
            Some(UndoAction::Unpinned { .. }) => tr!("Unpinned {count},", count),
            Some(UndoAction::Discarded { .. }) => tr!("Discarded {count},", count),
            None => String::new(),
        }
    }

    /// `SUMMARY`: the same for a screen reader, which hears it apart from the row it is about.
    fn spoken(&self) -> String {
        let (one, many) = match self.actions.first() {
            Some(UndoAction::Settled { .. }) => ("Settled {n} thread", "Settled {n} threads"),
            Some(UndoAction::Snoozed { .. }) => ("Snoozed {n} thread", "Snoozed {n} threads"),
            Some(UndoAction::Archived { .. }) => ("Archived {n} thread", "Archived {n} threads"),
            Some(UndoAction::Unpinned { .. }) => ("Unpinned {n} thread", "Unpinned {n} threads"),
            Some(UndoAction::Discarded { .. }) => ("Discarded {n} draft", "Discarded {n} drafts"),
            None => return String::new(),
        };
        crate::i18n::counted(self.actions.len(), one, many)
    }

    /// `UNDONE`.
    fn undone(&self) -> String {
        let (one, many) = match self.actions.first() {
            Some(UndoAction::Settled { .. }) => {
                ("Undid settle of {n} thread", "Undid settle of {n} threads")
            }
            Some(UndoAction::Snoozed { .. }) => {
                ("Undid snooze of {n} thread", "Undid snooze of {n} threads")
            }
            Some(UndoAction::Archived { .. }) => (
                "Undid archive of {n} thread",
                "Undid archive of {n} threads",
            ),
            Some(UndoAction::Unpinned { .. }) => {
                ("Undid unpin of {n} thread", "Undid unpin of {n} threads")
            }
            Some(UndoAction::Discarded { .. }) => {
                ("Undid discard of {n} draft", "Undid discard of {n} drafts")
            }
            None => return String::new(),
        };
        crate::i18n::counted(self.actions.len(), one, many)
    }

    /// The way to take it back (`threadUndoLabel`).
    pub fn undo_label(cx: &App) -> String {
        match crate::keybindings::shortcut("thread.undo", "mod+z", cx) {
            Some(spec) => tr!(
                "{shortcut} to undo",
                shortcut = crate::keybindings::label(&spec)
            ),
            None => t("Undo").to_owned(),
        }
    }
}

fn parse_favorites(settings: &Value) -> Vec<(String, String)> {
    settings["favorites"]
        .as_array()
        .map(|favorites| {
            favorites
                .iter()
                .filter_map(|favorite| {
                    Some((
                        favorite["provider"].as_str()?.to_owned(),
                        favorite["model"].as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Width over height from a PNG, GIF or JPEG header.
fn favicon_aspect(bytes: &[u8]) -> Option<f32> {
    let (width, height) = if bytes.starts_with(b"\x89PNG") && bytes.len() >= 24 {
        let be = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap_or([0; 4]));
        (be(16), be(20))
    } else if bytes.starts_with(b"GIF") && bytes.len() >= 10 {
        let le = |at: usize| u32::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]));
        (le(6), le(8))
    } else {
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Jpeg)
            .into_dimensions()
            .ok()?
    };
    (width > 0 && height > 0).then(|| width as f32 / height as f32)
}

/// The image format of favicon bytes (`PROJECT_FAVICON_EXTENSIONS` that GPUI can draw).
fn favicon_format(bytes: &[u8]) -> Option<gpui_kit::ImageFormat> {
    use gpui_kit::ImageFormat;
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
    if head.trim_start().starts_with("<svg") || head.trim_start().starts_with("<?xml") {
        return Some(ImageFormat::Svg);
    }
    Some(match image::guess_format(bytes).ok()? {
        image::ImageFormat::Png => ImageFormat::Png,
        image::ImageFormat::Jpeg => ImageFormat::Jpeg,
        image::ImageFormat::Gif => ImageFormat::Gif,
        image::ImageFormat::WebP => ImageFormat::Webp,
        image::ImageFormat::Bmp => ImageFormat::Bmp,
        image::ImageFormat::Ico => ImageFormat::Ico,
        _ => return None,
    })
}

/// [`Session::rpc`] for another entity, which gets the answer outside any update of the session
/// and may read it.
pub fn request<T: 'static>(
    session: &Entity<Session>,
    method: &'static str,
    payload: Value,
    cx: &mut Context<T>,
    on_done: impl FnOnce(&mut T, Result<Value, String>, &mut Context<T>) + 'static,
) {
    let read = session.read(cx);
    let answer = read.send_request(read.current, method, payload);
    cx.spawn(async move |this, cx| {
        let result = answer.await;
        let _ = this.update(cx, |this, cx| on_done(this, result, cx));
    })
    .detach();
}

fn linked_issues(thread: &ThreadShell) -> &[Value] {
    let issues = thread.extra.get("issues").and_then(Value::as_array);
    issues.map_or(&[], Vec::as_slice)
}

fn issue_key(link: &Value) -> String {
    ["tracker", "host", "scope", "key"]
        .map(|field| link[field].as_str().unwrap_or_default().to_lowercase())
        .join(" ")
}

fn started_in_background(thread: ThreadId, cx: &mut Context<Session>) {
    let session = cx.entity();
    let toast = crate::toast::Toast::new(crate::toast::Kind::Success, t("Started in background"))
        .timeout(Duration::from_secs(5))
        .action(
            crate::i18n::meaning(0x8165_e9cb_b12d_15bc, "Open"),
            move |cx| {
                let thread = thread.clone();
                session.update(cx, |this, cx| this.select_thread(thread, cx));
            },
        );
    crate::toast::show(toast, cx);
}
