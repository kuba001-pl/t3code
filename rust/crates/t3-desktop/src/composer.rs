//! The composer (`chat/ChatComposer.tsx`, `ComposerSurface.tsx`, `ComposerPrimaryActions.tsx`,
//! `ProviderModelPicker.tsx`): a multi-line prompt, the provider/model picker, send or stop,
//! the attachments, and the pending question's options above it.

mod attachments;
mod banners;
mod compact;
mod draft_store;
mod handoff;
pub mod keys;
mod lists;
mod queued;
mod rich;
mod stash;
mod suggestion;
pub use attachments::{
    ConfirmRemoveImage, DraftRow, SavedDraft, SavedDrafts, draft_written, has_attachments,
    names_threads,
};

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gpui_kit::Focusable as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{
    InlineToken, Input, InputContent, InputEvent, InputState, Textarea, TextareaState,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, ClickEvent, Context, Entity, FontWeight, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Task, Window, deferred, div, px, relative,
};
use t3_client::store::{
    DraftAnswer, build_answers, is_option_selected, set_custom_answer, toggle_option,
};
use t3_client::t3_protocol::common::{
    ModelSelection, OptionSelection, OptionValue, RuntimeMode, ThreadId,
};
use t3_client::t3_protocol::config::{
    ProviderOptionDescriptor, ServerProvider, ServerProviderModel,
};
use t3_client::t3_protocol::shell::ThreadShell;
use t3_client::t3_protocol::thread::{ResponseCapability, TurnItemBody, UserInputQuestion};
use t3_client::{ConnectionStatus, FailureCause};

use crate::i18n::t;
use crate::mentions::{self, Mentions};
use crate::permissions::{Closed, PermissionsMenu};
use crate::prefs::chat_width;
use crate::prefs::{dp, prompt_size};
use crate::session::balance::BeforeSend;
use crate::session::queue::{Delivery, Queue};
use crate::session::{DraftRestored, Outgoing, Selection, SelectionChanged, Session};
use crate::settings::widgets::ghost_button;
use crate::subagents::bar::{BarStatus, bar, is_provider_subagent};
use crate::theme::{Theme, mix, radius, radius_2xl};
use crate::ui::{Tipped, icon, provider_icon, theme};

/// Whether the stash row stands above the composer.
pub fn has_stash(cx: &App) -> bool {
    draft_store::DraftStore::stash_len(cx) > 0
}

/// `text-sm leading-relaxed`.
fn body_line() -> gpui_kit::Pixels {
    prompt_size() * 1.625
}
const PLACEHOLDER: &str = "Ask anything. @ files, $ skills, / commands";
/// The key that sends against the setting.
const MODIFIER: &str = if cfg!(target_os = "macos") {
    "Cmd"
} else {
    "Ctrl"
};
const APPROVAL_PLACEHOLDER: &str = "Send a message to decline and redirect the agent";
const QUESTION_PLACEHOLDER: &str = "Type your answer";
/// `COMPOSER_CONTEXT_TERMINAL_TEXT_MAX_CHARS`.
const TERMINAL_TEXT_MAX_CHARS: usize = 64_000;
const CHOOSE_PLACEHOLDER: &str = "Choose an option above";
const CHOSEN_PLACEHOLDER: &str =
    "Type your own answer, or leave this blank to use the selected option";

/// What becomes of the page once a message is sent (`ComposerSubmissionIntent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Intent {
    #[default]
    Foreground,
    /// A new draft opens and the message is worked on behind it.
    Background,
    /// The next thread of the list opens.
    Next,
    /// The opposite of the "Follow-up behavior" setting, for a running turn.
    Alternate,
}

/// A send that waits for the machine it goes to.
#[derive(Default)]
enum Placing {
    #[default]
    Idle,
    Running(Task<()>),
    Done,
}

pub struct Composer {
    session: Entity<Session>,
    placing: Placing,
    input: Entity<TextareaState>,
    /// The chips last given to the input, and whether its height must be laid out again.
    chip_ids: Vec<String>,
    /// The selection the text's Markdown was last drawn for.
    drawn_for: std::ops::Range<usize>,
    chips_settle: bool,
    picker_search: Entity<InputState>,
    placeholder: &'static str,
    picker_open: bool,
    /// The draft's branch toolbar (`ComposerSurface.ContextStrip`), set by the workspace.
    pub context_strip: Option<gpui_kit::AnyView>,
    /// The Permissions menu, from the footer's chip and from the model picker's footer.
    permissions: Entity<PermissionsMenu>,
    picker_permissions: Entity<PermissionsMenu>,
    /// The status of a provider's own subagent, which takes no messages.
    bar_status: Entity<BarStatus>,
    /// The trigger menu above the card.
    mentions: Mentions,
    /// Scrolls the menu's highlighted row into view.
    mention_list: gpui_kit::ScrollHandle,
    /// The provider tab the picker shows.
    pub picker_provider: Option<String>,
    /// The pending question's request, its draft answers by question id, and the question the
    /// banner shows. The text box is that question's typed answer.
    question_request: Option<String>,
    drafts: HashMap<String, DraftAnswer>,
    /// The question whose card is folded to its header.
    folded_question: Option<String>,
    /// The composer's laid-out width, from the last frame.
    width: f32,
    question_index: usize,
    /// The prompt typed before a question took the text box; it comes back after.
    stashed_prompt: Option<String>,
    /// Terminal excerpts added to chat, as context records by context id (`terminalContexts`).
    terminal_contexts: HashMap<String, serde_json::Value>,
    /// The queued message in the text box, in place of the thread's draft.
    editing: Option<queued::Editing>,
    recalled: keys::Recalled,
    /// Whether the last frame showed Stop, and when its place became another button.
    showed_stop: bool,
    stop_left: Option<std::time::Instant>,
    /// The record of the response the draft replies to (`replyTo`).
    reply: Option<serde_json::Value>,
    /// Threads whose next message starts a fresh provider session (`freshSessionArms`).
    fresh: HashSet<ThreadId>,
    /// Failed moves hidden here until the machine clears them, and an answer to one on its way.
    dismissed_handoffs: HashSet<String>,
    handoff_busy: bool,
    banners: banners::Banners,
    child_approvals: Entity<crate::approval::ChildApprovals>,
    attachments: attachments::Attachments,
    stash: stash::Stash,
    suggestion: suggestion::Suggestion,
    compact: compact::Compact,
    _subscriptions: Vec<Subscription>,
}

impl Composer {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 9)
                .submit_on_enter(true)
        });
        let permissions = cx.new(|cx| PermissionsMenu::new(session.clone(), cx));
        let picker_permissions = cx.new(|cx| PermissionsMenu::new(session.clone(), cx));
        let bar_status = cx.new(|cx| BarStatus::new(session.clone(), cx));
        let picker_search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t("Search models...")));
        let thread = session.read(cx).thread.clone();
        let subscriptions =
            vec![
                cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::PressEnter {
                            shift: false,
                            secondary,
                        } => this.pressed_enter(*secondary, window, cx),
                        InputEvent::Change => {
                            this.cancel_hold(cx);
                            this.close_stash();
                            this.typed_answer(cx);
                            this.sync_chips(cx);
                            this.follow_mentions(cx);
                            this.reveal_mismatch(cx);
                            cx.notify();
                        }
                        _ => {}
                    }
                }),
                // Marks show around the caret, wherever it was put.
                cx.observe(&input, |this, input, cx| {
                    if input.read(cx).selected_range() != this.drawn_for {
                        this.sync_chips(cx);
                    }
                }),
                cx.observe_global::<crate::settings::store::ClientSettings>(|this, cx| {
                    this.sync_chips(cx);
                }),
                cx.observe_global::<draft_store::StashChanges>(|_, cx| cx.notify()),
                cx.observe(&permissions, |_, _, cx| cx.notify()),
                // Whatever changed the draft, the copy on disk follows.
                cx.observe_self(|this, cx| this.note_draft(cx)),
                cx.observe(&picker_permissions, |_, _, cx| cx.notify()),
                cx.subscribe_in(&permissions, window, |this, _, _: &Closed, window, cx| {
                    this.focus(window, cx);
                }),
                cx.subscribe_in(
                    &picker_permissions,
                    window,
                    |this, _, _: &Closed, window, cx| {
                        this.picker_search
                            .update(cx, |search, cx| search.focus(window, cx));
                    },
                ),
                cx.subscribe(&picker_search, |_, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                }),
                cx.subscribe_in(
                    &session,
                    window,
                    |this, _, _: &SelectionChanged, window, cx| {
                        this.picker_open = false;
                        this.close_stash();
                        this.close_permissions(cx);
                        this.end_edit(true, window, cx);
                        this.switch_draft(window, cx);
                        cx.notify();
                    },
                ),
                cx.subscribe_in(&session, window, Self::restore_draft),
                cx.subscribe_in(
                    &session,
                    window,
                    |this, _, event: &crate::thread_end::EditQueued, window, cx| {
                        this.edit_queued(&event.0, window, cx);
                    },
                ),
                cx.subscribe_in(
                    &session,
                    window,
                    |this, _, event: &crate::session::checkout::ComposeTask, window, cx| {
                        this.append_task(&event.0, window, cx);
                    },
                ),
                cx.subscribe_in(
                    &session,
                    window,
                    |this, _, event: &crate::reply::ReplyRequested, window, cx| {
                        this.reply_to(&event.0, window, cx);
                    },
                ),
                cx.observe_in(&session, window, |this, _, window, cx| {
                    this.follow_connection(window, cx);
                    this.follow_suggestion(cx);
                    this.await_compaction(cx);
                    this.await_reset(cx);
                    this.follow_limits(cx);
                    this.reveal_mismatch(cx);
                    cx.notify();
                }),
                cx.observe_in(&thread, window, |this, _, window, cx| {
                    this.follow_edit(window, cx);
                    this.session.update(cx, Session::settle_picks);
                    this.follow_suggestion(cx);
                    this.await_compaction(cx);
                    this.await_reset(cx);
                    this.follow_limits(cx);
                    this.reveal_mismatch(cx);
                    cx.notify();
                }),
                {
                    // Ahead of the editor's own bindings, so the open menu owns its keys.
                    let composer = cx.entity().downgrade();
                    cx.intercept_keystrokes(move |event, window, cx| {
                        let _ = composer.update(cx, |this, cx| {
                            this.intercept_menu_key(event, window, cx);
                        });
                    })
                },
                {
                    // Caret moves change no text; the trigger follows the caret like the web's
                    // selection-driven `detectComposerTrigger`, closing or reopening the menu.
                    cx.observe_keystrokes(|this, event, window, cx| {
                        let key = event.keystroke.key.as_str();
                        if matches!(key, "left" | "right" | "home" | "end" | "up" | "down")
                            && this.input.read(cx).focus_handle(cx).is_focused(window)
                        {
                            this.follow_mentions(cx);
                            cx.notify();
                        }
                    })
                },
            ];
        let child_approvals =
            cx.new(|cx| crate::approval::ChildApprovals::new(session.clone(), cx));
        let mut composer = Self {
            session,
            child_approvals,
            input,
            placing: Placing::Idle,
            chip_ids: Vec::new(),
            drawn_for: 0..0,
            chips_settle: false,
            picker_search,
            placeholder: t(PLACEHOLDER),
            picker_open: false,
            context_strip: None,
            permissions,
            picker_permissions,
            bar_status,
            mentions: Mentions::default(),
            mention_list: gpui_kit::ScrollHandle::new(),
            picker_provider: None,
            question_request: None,
            drafts: HashMap::new(),
            folded_question: None,
            width: f32::MAX,
            question_index: 0,
            stashed_prompt: None,
            terminal_contexts: HashMap::new(),
            editing: None,
            showed_stop: false,
            stop_left: None,
            recalled: keys::Recalled::default(),
            reply: None,
            fresh: HashSet::new(),
            dismissed_handoffs: HashSet::new(),
            handoff_busy: false,
            banners: banners::Banners::default(),
            attachments: attachments::Attachments::default(),
            stash: stash::Stash::default(),
            suggestion: suggestion::Suggestion::default(),
            compact: compact::Compact::default(),
            _subscriptions: subscriptions,
        };
        composer.switch_draft(window, cx);
        cx.on_release(Self::keep_draft).detach();
        composer
    }

    pub fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.input.read(cx).focus_handle(cx).is_focused(window)
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.provider_subagent(cx).is_some() {
            return;
        }
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    /// The open thread, when a provider runs it by itself.
    fn provider_subagent<'a>(&self, cx: &'a App) -> Option<&'a ThreadShell> {
        let session = self.session.read(cx);
        let Selection::Thread(id) = &session.selection else {
            return None;
        };
        let thread = session.shell.threads.get(id)?;
        is_provider_subagent(thread).then_some(thread)
    }

    /// Opens, narrows or closes the trigger menu as the text or caret changes.
    fn follow_mentions(&mut self, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        let text = input.value().to_string();
        let cursor = input.cursor();
        let before = self.mentions.trigger.clone();
        if let Some(query) = self.mentions.follow(&text, cursor) {
            self.search_mentions(query, cx);
        }
        if self.mentions.trigger != before {
            self.rebuild_items(false, cx);
        }
    }

    /// The selected provider's user-invocable skills, as `(name, description)`.
    fn provider_skills(&self, cx: &App) -> Vec<(String, String)> {
        let session = self.session.read(cx);
        self.effective_model(cx)
            .and_then(|model| {
                session
                    .providers
                    .iter()
                    .find(|provider| provider.instance_id == model.instance_id)
            })
            .map(|provider| {
                provider
                    .skills
                    .iter()
                    .filter(|skill| {
                        skill["enabled"].as_bool() != Some(false)
                            && skill["userInvocable"].as_bool() != Some(false)
                    })
                    .filter_map(|skill| {
                        let name = skill["name"].as_str()?.to_owned();
                        let description = skill["shortDescription"]
                            .as_str()
                            .or(skill["description"].as_str())
                            .map(str::to_owned)
                            .or_else(|| {
                                Some(tr!("{scope} skill", scope = skill["scope"].as_str()?))
                            })
                            .unwrap_or_default();
                        Some((name, description))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The rows for the open trigger (`useComposerMenuItems`): for `@`, threads, models and
    /// projects ahead of the workspace's files; `/` commands; `$` skills; `#` pull requests.
    /// Recomputes the menu rows. The highlight follows its row only while the query is the same
    /// (results arriving for it); a new query starts again at the top, as the web's does.
    fn rebuild_items(&mut self, same_query: bool, cx: &mut Context<Self>) {
        let Some(trigger) = self.mentions.trigger.clone() else {
            self.mentions.items.clear();
            return;
        };
        let items = match trigger.kind {
            mentions::Kind::Path => self.path_items(&trigger.query, cx),
            mentions::Kind::Slash => self.command_items(&trigger, cx),
            mentions::Kind::Skill => {
                let query = trigger.query.to_lowercase();
                let mut matched: Vec<(i64, mentions::Item)> = self
                    .provider_skills(cx)
                    .into_iter()
                    .filter_map(|(name, description)| {
                        let score = if query.is_empty() {
                            Some(0)
                        } else {
                            mentions::score_query(
                                &name.to_lowercase(),
                                &query,
                                0,
                                Some(2),
                                Some(4),
                                Some(6),
                                Some(100),
                                &["-", "_", ":"],
                                false,
                            )
                        }?;
                        Some((
                            score,
                            mentions::Item {
                                id: format!("skill:{name}"),
                                label: name.clone(),
                                kind: mentions::ItemKind::Skill { name, slash: false },
                                description: if description.is_empty() {
                                    t("Run provider skill").into()
                                } else {
                                    description
                                },
                            },
                        ))
                    })
                    .collect();
                matched.sort_by_key(|(score, _)| *score);
                matched.into_iter().map(|(_, item)| item).collect()
            }
            // Needs `pullRequests.list` for a project with a repository; this server's projects
            // report none, so the menu says pull requests are unavailable, as the web's does.
            mentions::Kind::PullRequest => Vec::new(),
        };
        let keep = same_query
            .then(|| self.mentions.items.get(self.mentions.highlight))
            .flatten()
            .map(|item| item.id.clone());
        self.mentions.items = items;
        self.mentions.highlight = keep
            .and_then(|id| self.mentions.items.iter().position(|item| item.id == id))
            .unwrap_or(0);
        mentions::reveal(
            &self.mention_list,
            self.mentions.highlight,
            self.mentions.items.len(),
        );
    }

    /// `@`: `matchComposerThreadItems`, `matchComposerModelItems`, `matchComposerProjectItems`,
    /// then the workspace search's files and folders in server order.
    fn path_items(&self, raw_query: &str, cx: &App) -> Vec<mentions::Item> {
        let session = self.session.read(cx);
        let query = mentions::fold(raw_query);
        let (thread_limit, project_limit) = mentions::limits();
        let mut items = Vec::new();
        if !query.is_empty() {
            let current = match &session.selection {
                Selection::Thread(id) => Some(id.clone()),
                _ => None,
            };
            let mut threads: Vec<(f32, i64, &ThreadShell)> = session
                .shell
                .threads
                .values()
                .filter(|thread| {
                    crate::palette::searchable(thread) && Some(&thread.id) != current.as_ref()
                })
                .filter_map(|thread| {
                    mentions::score_title(&thread.title, &query)
                        .map(|score| (score, crate::palette::recent_use(thread), thread))
                })
                .collect();
            threads.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));
            items.extend(
                threads
                    .into_iter()
                    .take(thread_limit)
                    .map(|(_, _, thread)| mentions::Item {
                        id: format!("thread:{}", thread.id),
                        kind: mentions::ItemKind::Thread {
                            thread_id: thread.id.clone(),
                            project_id: thread.project_id.clone(),
                            title: thread.title.clone(),
                        },
                        label: thread.title.clone(),
                        description: t("Thread").into(),
                    }),
            );
        }
        let flag = |extra: &serde_json::Map<String, serde_json::Value>, key: &str| {
            extra.get(key).and_then(serde_json::Value::as_bool) == Some(true)
        };
        let candidates: Vec<mentions::ModelCandidate> = session
            .usable_providers()
            .flat_map(|provider| {
                let provider_name = provider
                    .display_name
                    .clone()
                    .unwrap_or_else(|| provider.instance_id.clone());
                provider
                    .models
                    .iter()
                    .filter(move |model| {
                        !flag(&model.extra, "isLegacy") && !flag(&model.extra, "isUnavailable")
                    })
                    .map(move |model| mentions::ModelCandidate {
                        instance_id: provider.instance_id.clone(),
                        slug: model.slug.clone(),
                        name: model.name.clone(),
                        short_name: model.short_name.clone(),
                        sub_provider: model
                            .extra
                            .get("subProvider")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        driver: provider.driver.clone(),
                        provider_name: provider_name.clone(),
                    })
            })
            .collect();
        for index in mentions::rank_models(&candidates, raw_query) {
            let model = &candidates[index];
            items.push(mentions::Item {
                id: format!("model:{}:{}", model.instance_id, model.slug),
                kind: mentions::ItemKind::Model {
                    instance_id: model.instance_id.clone(),
                    model: model.slug.clone(),
                },
                label: model.name.clone(),
                description: model
                    .sub_provider
                    .clone()
                    .unwrap_or_else(|| model.provider_name.clone()),
            });
        }
        if !query.is_empty() {
            let mut projects: Vec<_> = session
                .shell
                .projects
                .iter()
                .filter(|project| {
                    let folder = project
                        .workspace_root
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or_default();
                    project
                        .extra
                        .get("archivedAt")
                        .is_none_or(serde_json::Value::is_null)
                        && !flag(&project.extra, "isScratch")
                        && (mentions::fold(&project.title).contains(&query)
                            || mentions::fold(folder).contains(&query))
                })
                .collect();
            projects.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            items.extend(
                projects
                    .into_iter()
                    .take(project_limit)
                    .map(|project| mentions::Item {
                        id: format!("project:{}", project.id),
                        kind: mentions::ItemKind::Path {
                            path: project.workspace_root.clone(),
                            directory: true,
                        },
                        label: project.title.clone(),
                        description: project.workspace_root.clone(),
                    }),
            );
        }
        items.extend(self.mentions.entries.iter().map(mentions::Item::path));
        items
    }

    /// `/`: `/model`, then the provider's own commands at the prompt's start
    /// (`slashCommandItemsForPromptPosition`), ranked by `searchSlashCommandItems`.
    fn command_items(&self, trigger: &mentions::Trigger, cx: &App) -> Vec<mentions::Item> {
        let session = self.session.read(cx);
        let fresh = self.fresh_offered(cx);
        let mut items = vec![mentions::Item {
            id: "slash:model".into(),
            kind: mentions::ItemKind::Command("model"),
            label: "/model".into(),
            description: t("Switch response model for this thread").into(),
        }];
        if trigger.start == 0
            && session.side_chats_offered()
            && matches!(session.selection, Selection::Thread(_))
        {
            let blocked = session.side_chat_blocked(cx);
            for (command, description) in [
                ("side", t("Ask a side question in a new side chat")),
                ("btw", t("Same as /side")),
            ] {
                items.push(mentions::Item {
                    id: format!("slash:{command}"),
                    kind: mentions::ItemKind::Command(command),
                    label: format!("/{command}"),
                    description: blocked.unwrap_or(description).into(),
                });
            }
        }
        if trigger.start == 0 && fresh {
            items.push(mentions::Item {
                id: "slash:clear".into(),
                kind: mentions::ItemKind::Command("clear"),
                label: "/clear".into(),
                description: t("Start a fresh session; earlier messages stay visible").into(),
            });
        }
        let limits = trigger.start == 0 && self.usage_limits_offered(cx);
        if limits {
            items.push(mentions::Item {
                id: "slash:usage-limits".into(),
                kind: mentions::ItemKind::Command("usage-limits"),
                label: "/usage-limits".into(),
                description: "Show this provider's usage limits".into(),
            });
        }
        let provider = self.effective_model(cx).and_then(|model| {
            session
                .providers
                .iter()
                .find(|provider| provider.instance_id == model.instance_id)
        });
        let in_menu = crate::settings::store::client_read("showSkillsInSlashMenu", cx)
            != serde_json::Value::Bool(false);
        let mut skills = self.provider_skills(cx);
        // Claude Code lists each skill as a native command too; the command then stands for it.
        let shadows = in_menu && provider.is_some_and(|entry| entry.driver == "claudeAgent");
        let same = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
        if let Some(provider) = provider
            && trigger.start == 0
        {
            items.extend(provider.slash_commands.iter().filter_map(|command| {
                let name = command["name"].as_str()?.to_owned();
                if !shadows && skills.iter().any(|(skill, _)| same(skill, &name)) {
                    return None;
                }
                // T3's own `/clear` replaces the provider's; `/compact` needs the server's say.
                if (name == "clear" && fresh)
                    || name == "compact"
                    || (name == "usage-limits" && limits)
                {
                    return None;
                }
                let description = command["description"]
                    .as_str()
                    .or(command["input"]["hint"].as_str())
                    .unwrap_or(t("Run provider command"))
                    .to_owned();
                Some(mentions::Item {
                    id: format!("provider-slash-command:{name}"),
                    label: format!("/{name}"),
                    kind: mentions::ItemKind::ProviderCommand(name),
                    description,
                })
            }));
        }
        if in_menu {
            let mut seen: HashSet<String> = items
                .iter()
                .filter_map(|item| match &item.kind {
                    mentions::ItemKind::ProviderCommand(name) => Some(name.trim().to_lowercase()),
                    _ => None,
                })
                .collect();
            skills.retain(|(name, _)| seen.insert(name.trim().to_lowercase()));
            items.extend(
                skills
                    .into_iter()
                    .map(|(name, description)| mentions::Item {
                        id: format!("skill:{name}"),
                        label: format!("/skill:{name}"),
                        kind: mentions::ItemKind::Skill { name, slash: true },
                        description,
                    }),
            );
        }
        mentions::rank_commands(items, &trigger.query)
    }

    /// Ticks or clears the task whose mark is at `range`; the caret stays where it is.
    fn tick_task(
        &mut self,
        range: std::ops::Range<usize>,
        done: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = self.input.read(cx).value();
        let Some(open) = text.get(range.clone()).and_then(|mark| mark.find('[')) else {
            return;
        };
        let at = range.start + open + 1;
        self.input.update(cx, |input, cx| {
            let selection = input.selected_range();
            // Its token stands for the whole mark, so the letter in it cannot be replaced alone.
            let mark = &text[range.clone()];
            let next = format!(
                "{}{}{}",
                &mark[..at - range.start],
                if done { "x" } else { " " },
                &mark[at - range.start + 1..]
            );
            input.set_selected_range(range, cx);
            input.insert(next, window, cx);
            input.set_selected_range(selection, cx);
        });
        self.sync_chips(cx);
        cx.notify();
    }

    fn is_rich(&self, cx: &mut App) -> bool {
        crate::settings::store::client_value("composerRichTextEnabled", cx) != false
    }

    /// Edits the list the caret is in; false when it is in none.
    fn edit_list(
        &mut self,
        edit: fn(&str, usize) -> Option<lists::Edit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_rich(cx) || self.active_question(cx).is_some() {
            return false;
        }
        let input = self.input.read(cx);
        let selection = input.selected_range();
        let text = input.value();
        if !selection.is_empty() || input.is_composing() {
            return false;
        }
        let Some(edit) = edit(&text, selection.start) else {
            return false;
        };
        self.input.update(cx, |input, cx| {
            input.set_selected_range(edit.range, cx);
            input.insert(edit.text, window, cx);
            input.set_selected_range(edit.caret..edit.caret, cx);
        });
        self.typed_answer(cx);
        self.sync_chips(cx);
        self.follow_mentions(cx);
        cx.notify();
        true
    }

    /// Re-derives the prompt's chips from its text (`collectComposerInlineTokens`), so the
    /// editor shows each reference as one atomic chip while the text keeps its source.
    fn sync_chips(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().to_string();
        let triage = crate::session::triage::is_prompt(&text);
        if self.session.read(cx).triage_draft != triage {
            self.session.update(cx, |session, cx| {
                session.triage_draft = triage;
                cx.notify();
            });
        }
        let skills: Vec<String> = self
            .provider_skills(cx)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let session = self.session.read(cx);
        let model_label = |instance: &str, slug: &str| {
            session
                .usable_providers()
                .find(|provider| provider.instance_id == instance)?
                .models
                .iter()
                .find(|model| model.slug == slug)
                .map(|model| model.name.clone())
        };
        let chips = crate::chips::composer_chips(&text, model_label, |name| {
            skills
                .iter()
                .any(|skill| skill == name)
                .then(|| name.to_owned())
        });
        let ids: Vec<String> = chips.iter().map(|(_, chip, _)| chip.id()).collect();
        if ids != self.chip_ids {
            self.chip_ids = ids;
            self.chips_settle = true;
        }
        let selection = self.input.read(cx).selected_range();
        self.drawn_for = selection.clone();
        let taken: Vec<_> = chips.iter().map(|(range, _, _)| range.clone()).collect();
        // An answer is plain text.
        let rich = if self.is_rich(cx) && self.active_question(cx).is_none() {
            rich::format(&text, &selection, &taken, theme(cx))
        } else {
            rich::Rich::default()
        };
        let mut content = InputContent::new(text.clone());
        for (range, sign) in rich.signs {
            let token = sign.token(&text[range.clone()]);
            if let Ok(next) = content.clone().with_token(range, token) {
                content = next;
            }
        }
        for (range, chip, label) in chips {
            let token =
                InlineToken::new(chip.id(), text[range.clone()].to_owned()).with_label(label);
            if let Ok(next) = content.clone().with_token(range, token) {
                content = next;
            }
        }
        self.input.update(cx, |input, cx| {
            let _ = input.set_tokens(content, cx);
            input.set_decorations(rich.styles, cx);
            input.set_font_families(rich::families(rich.code), cx);
        });
        self.reconcile_files(&text, cx);
    }

    /// The threads and terminal excerpts the prompt still names and the draft's attachments, as
    /// message context records (`referencedThreadContexts` + `buildMessageContext`).
    fn message_context(&self, text: &str, cx: &App) -> Option<serde_json::Value> {
        let session = self.session.read(cx);
        let environment = session.environment_id()?.to_owned();
        let mut seen = HashSet::new();
        let mut records: Vec<serde_json::Value> =
            crate::chips::composer_chips(&format!("{text} "), |_, _| None, |_| None)
                .into_iter()
                .filter_map(|(_, chip, label)| match chip {
                    crate::chips::Chip::Thread { thread_id } if seen.insert(thread_id.clone()) => {
                        let label = mentions::context_label(&label, "thread");
                        Some(serde_json::json!({
                            "version": 1,
                            "contextId": format!("thread_{thread_id}"),
                            "label": label,
                            "kind": "thread",
                            "environmentId": environment,
                            "threadId": thread_id,
                            "title": label,
                        }))
                    }
                    crate::chips::Chip::Terminal { context_id }
                        if seen.insert(context_id.clone()) =>
                    {
                        self.terminal_contexts.get(&context_id).cloned()
                    }
                    _ => None,
                })
                .collect();
        records.extend(
            self.attached(cx)
                .iter()
                .filter_map(crate::attachments::Attachment::context_record),
        );
        records.extend(self.reply.clone());
        (!records.is_empty()).then(|| serde_json::json!({"version": 1, "records": records}))
    }

    /// The checkout the thread works in: its worktree, else its project.
    fn mention_cwd(&self, cx: &App) -> Option<String> {
        self.session.read(cx).workspace_folder()
    }

    /// `projects.searchEntries`, debounced; the previous rows stay until the answer lands.
    fn search_mentions(&mut self, query: String, cx: &mut Context<Self>) {
        let (Some(cwd), Some(client)) = (
            self.mention_cwd(cx),
            self.session.read(cx).client().cloned(),
        ) else {
            return;
        };
        let trimmed: String = query.trim().chars().take(256).collect();
        self.mentions.loading = true;
        self.mentions.search = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(mentions::SEARCH_DEBOUNCE_MS))
                .await;
            let input = serde_json::json!({
                "cwd": cwd,
                "query": trimmed,
                "limit": mentions::SEARCH_LIMIT,
            });
            let result = crate::bridge::spawn(async move {
                client
                    .call::<serde_json::Value>("projects.searchEntries", input)
                    .await
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if this.mentions.trigger.as_ref().map(|t| &t.query) != Some(&query) {
                    return;
                }
                this.mentions.loading = false;
                this.mentions.answered = Some(query);
                this.mentions.entries = result
                    .and_then(Result::ok)
                    .and_then(|page| page["entries"].as_array().cloned())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|entry| {
                        Some(mentions::Entry {
                            path: entry["path"].as_str()?.to_owned(),
                            directory: entry["kind"].as_str() == Some("directory"),
                        })
                    })
                    .collect();
                this.rebuild_items(true, cx);
                cx.notify();
            });
        }));
    }

    /// Each row's leading icon (`ComposerCommandMenuItem`): file or folder, the speech bubbles
    /// for threads, the provider's mark for models; commands and skills have none.
    fn menu_icons(&self, theme: &Theme, cx: &App) -> Vec<Option<AnyElement>> {
        let session = self.session.read(cx);
        self.mentions
            .items
            .iter()
            .map(|item| match &item.kind {
                mentions::ItemKind::Model { instance_id, .. } => {
                    Some(provider_icon(instance_id, session, dp(16.), theme))
                }
                _ => mentions::plain_icon(item, theme),
            })
            .collect()
    }

    /// Replaces the trigger with the row's text and a space (`onSelectComposerItem`); `/model`
    /// clears the trigger and opens the model picker instead.
    fn pick_mention(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(trigger), Some(item)) = (
            self.mentions.trigger.clone(),
            self.mentions.items.get(index).cloned(),
        ) else {
            return;
        };
        let text = self.input.read(cx).value().to_string();
        self.mentions.close();
        let Some(replacement) = item.replacement() else {
            self.input.update(cx, |input, cx| {
                input.set_selected_range(trigger.start..trigger.end, cx);
                input.replace(String::new(), window, cx);
            });
            self.rebuild_items(false, cx);
            match item.kind {
                mentions::ItemKind::Command("model") => self.set_picker_open(true, window, cx),
                mentions::ItemKind::Command("clear") => self.set_fresh(true, cx),
                mentions::ItemKind::Command("usage-limits") => {
                    self.open_usage_limits(cx);
                }
                _ => {}
            }
            cx.notify();
            return;
        };
        // `extendReplacementRangeForTrailingSpace`: a space already after the token is reused.
        let end = if text[trigger.end..].starts_with(' ') {
            trigger.end + 1
        } else {
            trigger.end
        };
        self.input.update(cx, |input, cx| {
            input.set_selected_range(trigger.start..end, cx);
            input.replace(replacement, window, cx);
        });
        self.sync_chips(cx);
        self.follow_mentions(cx);
        cx.notify();
    }

    /// Up/Down move, Enter/Tab pick, Escape dismisses while the menu is open and the editor has
    /// focus (`composerCommandKey.ts`).
    fn intercept_menu_key(
        &mut self,
        event: &gpui_kit::KeystrokeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.input.read(cx).focus_handle(cx).is_focused(window) {
            return;
        }
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        if self.stash_key(keystroke, window, cx) {
            cx.stop_propagation();
            return;
        }
        let taken = match keystroke.key.as_str() {
            "v" if modifiers.control && !modifiers.alt && !modifiers.platform => {
                self.paste(modifiers.shift, window, cx)
            }
            "escape" if !self.mentions.open() => {
                let editing = self.editing.is_some();
                self.dismiss_suggestion(cx) || self.cancel_hold(cx) || {
                    self.end_edit(false, window, cx);
                    editing
                }
            }
            "tab" | "right" if !modifiers.modified() && !self.mentions.open() => {
                self.accept_suggestion(window, cx)
            }
            key @ ("up" | "down") if !modifiers.modified() && !self.mentions.open() => {
                self.step_history(key == "up", window, cx)
            }
            _ => self.send_key(keystroke, window, cx),
        };
        if taken {
            cx.stop_propagation();
            return;
        }
        let plain = !modifiers.control && !modifiers.alt && !modifiers.platform;
        let taken = self.menu_key(&keystroke.key, plain, modifiers.shift, window, cx)
            || plain
                && match (keystroke.key.as_str(), modifiers.shift) {
                    ("enter", true) => self.edit_list(lists::enter, window, cx),
                    ("tab", false) => self.edit_list(lists::indent, window, cx),
                    ("tab", true) => self.edit_list(lists::outdent, window, cx),
                    _ => false,
                };
        if taken {
            cx.stop_propagation();
        }
    }

    /// Runs a key on the open `@` menu; false when the menu leaves it to the editor.
    pub fn menu_key(
        &mut self,
        key: &str,
        plain: bool,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.mentions.open() {
            return false;
        }
        match key {
            "up" | "down" if plain => {
                self.mentions.move_highlight(key == "down");
                mentions::reveal(
                    &self.mention_list,
                    self.mentions.highlight,
                    self.mentions.items.len(),
                );
            }
            "enter" | "tab" if plain && !shift => {
                if let Some(index) = self.mentions.highlighted() {
                    self.pick_mention(index, window, cx);
                }
            }
            "escape" => self.mentions.dismiss(),
            _ => return false,
        }
        cx.notify();
        true
    }

    /// Types `text` at the caret, as keystrokes would (debug automation).
    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn insert_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.insert(text.to_owned(), window, cx));
        self.typed_answer(cx);
        self.sync_chips(cx);
        self.follow_mentions(cx);
        cx.notify();
    }

    /// `addTerminalContext`: the excerpt goes in at the caret as an inline reference.
    pub fn add_terminal_context(
        &mut self,
        context: &crate::terminal::drawer::AddTerminalContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Answers are plain text, so a terminal excerpt cannot ride along with one.
        if self.active_question(cx).is_some() {
            crate::toast::show(
                crate::toast::Toast::new(
                    crate::toast::Kind::Info,
                    t("Terminal output can't be added to a question answer."),
                )
                .description(t(
                    "Answer or dismiss the question first, then add it to chat.",
                )),
                cx,
            );
            return;
        }
        let id = uuid::Uuid::new_v4().to_string();
        let range = if context.line_start == context.line_end {
            format!("line {}", context.line_start)
        } else {
            format!("lines {}-{}", context.line_start, context.line_end)
        };
        let label =
            mentions::context_label(&format!("{} {range}", context.terminal_label), "terminal");
        let text = context.text.replace("\r\n", "\n");
        let text: String = text
            .trim_matches('\n')
            .chars()
            .take(TERMINAL_TEXT_MAX_CHARS)
            .collect();
        self.terminal_contexts.insert(
            id.clone(),
            serde_json::json!({
                "version": 1,
                "contextId": format!("terminal_{id}"),
                "kind": "terminal",
                "label": label,
                "terminalId": context.terminal_id,
                "terminalLabel": context.terminal_label,
                "lineStart": context.line_start,
                "lineEnd": context.line_end,
                "text": text,
            }),
        );
        self.insert_reference(
            &format!("[{label}](t3-context://v1/terminal/terminal_{id}) "),
            window,
            cx,
        );
    }

    /// `insertInlineContextReference`: at the caret, a space before it unless one is there.
    fn insert_reference(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.input.read(cx).value().to_string();
        let cursor = self.input.read(cx).cursor().min(value.len());
        let boundary = value[..cursor]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace());
        let reference = format!("{}{text}", if boundary { " " } else { "" });
        self.input
            .update(cx, |input, cx| input.insert(reference, window, cx));
        self.typed_answer(cx);
        self.sync_chips(cx);
        self.follow_mentions(cx);
        self.input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// `insertTextAtEnd(text, {ensureLeadingBoundary})`: a space first unless one is there.
    pub fn insert_at_end(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.input.read(cx).value().to_string();
        let boundary = value
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace());
        self.input.update(cx, |input, cx| {
            input.set_selected_range(value.len()..value.len(), cx);
            input.insert(
                format!("{}{text}", if boundary { " " } else { "" }),
                window,
                cx,
            );
            input.focus(window, cx);
        });
        self.typed_answer(cx);
        self.sync_chips(cx);
        self.follow_mentions(cx);
        cx.notify();
    }

    /// `appendHandoff`: a task after what is written, unless it is there already.
    fn append_task(&mut self, task: &str, window: &mut Window, cx: &mut Context<Self>) {
        let written = self.input.read(cx).value().to_string();
        let (kept, task) = (written.trim_end(), task.trim());
        if !format!("\n\n{}\n\n", kept.trim_start()).contains(&format!("\n\n{task}\n\n")) {
            let next = if kept.is_empty() {
                task.to_owned()
            } else {
                format!("{kept}\n\n{task}")
            };
            self.set_text(&next, window, cx);
        }
        self.focus(window, cx);
    }

    /// `composerPromptLink` without context: what is written as a link that opens a draft.
    /// `composerPromptLink`: with the prompt alone, and with the project's repository and the
    /// model where that repository is known.
    pub fn prompt_links(&self, cx: &App) -> (Option<String>, Option<String>) {
        let prompt = crate::chips::with_labels(&self.input.read(cx).value());
        let link = |context: &[_]| crate::message_footer::prompt_link(&prompt, context);
        let session = self.session.read(cx);
        let project = session.current_project(cx);
        let repository = (session.shell.projects.iter())
            .find(|shell| Some(&shell.id) == project.as_ref())
            .and_then(crate::project_groups::link_repository);
        let with_context = repository.and_then(|repository| {
            let mut context = vec![("repo", repository)];
            if let Some(model) = self.effective_model(cx)
                && let Some(provider) = (session.providers.iter())
                    .find(|provider| provider.instance_id == model.instance_id)
            {
                context.push(("provider", provider.driver.clone()));
                context.push(("model", model.model));
            }
            link(&context)
        });
        (link(&[]), with_context)
    }

    pub fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.set_value(text.to_owned(), window, cx);
            // `focusAtEnd`.
            input.set_selected_range(text.len()..text.len(), cx);
        });
        // `set_value` emits no change event: follow the new text's trigger and chips here.
        self.follow_mentions(cx);
        self.sync_chips(cx);
    }

    /// The model the next send uses: the user's pick, else the open thread's, else the first
    /// usable provider's default.
    pub fn effective_model(&self, cx: &App) -> Option<ModelSelection> {
        let session = self.session.read(cx);
        let usable = |model: &ModelSelection| {
            session.providers.is_empty()
                || session
                    .usable_providers()
                    .any(|provider| provider.instance_id == model.instance_id)
        };
        let picked = session.picks(cx).and_then(|picks| picks.model.as_ref());
        if let Some(model) = picked.filter(|model| usable(model)) {
            return Some(model.clone());
        }
        if let Selection::Thread(_) = session.selection
            && let Some(detail) = &session.thread.read(cx).detail
            && session
                .usable_providers()
                .any(|provider| provider.instance_id == detail.thread.model_selection.instance_id)
        {
            return Some(detail.thread.model_selection.clone());
        }
        let provider = session.usable_providers().next()?;
        let model = provider
            .models
            .iter()
            .find(|model| model.is_default == Some(true))
            .or_else(|| provider.models.first())?;
        Some(ModelSelection::new(&provider.instance_id, &model.slug))
    }

    pub fn select_model(&mut self, model: ModelSelection, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.pick_model(model, cx));
        cx.notify();
    }

    fn pick_effort(&mut self, id: &str, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let Some(mut model) = self.effective_model(cx) else {
            return;
        };
        let descriptor = Self::catalog(session, &model)
            .and_then(|(_, model)| effort_id(model))
            .map(str::to_owned);
        let Some(descriptor) = descriptor else { return };
        let options = model.options.get_or_insert_default();
        options.retain(|option| option.id != descriptor);
        options.push(OptionSelection {
            id: descriptor,
            value: OptionValue::String(id.to_owned()),
        });
        self.select_model(model, cx);
    }

    /// `composer.increaseEffort` and `composer.decreaseEffort`, going around at the ends.
    pub(super) fn step_effort(&mut self, up: bool, cx: &mut Context<Self>) {
        if self.editing.is_some() || self.pending_question(cx).is_some() {
            return;
        }
        let session = self.session.read(cx);
        let next = self.effective_model(cx).and_then(|selection| {
            let (_, model) = Self::catalog(session, &selection)?;
            let (_, options) = effort_descriptor(model)?;
            let chosen = chosen_effort(&selection);
            let at = options.iter().position(|(id, _, is_default)| {
                chosen.as_deref().map_or(*is_default, |chosen| chosen == id)
            })?;
            let count = options.len();
            let next = (at + if up { 1 } else { count - 1 }) % count;
            (next != at).then(|| options[next].0.clone())
        });
        if let Some(next) = next {
            self.pick_effort(&next, cx);
        }
    }

    fn close_permissions(&self, cx: &mut Context<Self>) {
        for menu in [&self.permissions, &self.picker_permissions] {
            menu.update(cx, PermissionsMenu::close);
        }
    }

    fn toggle_permissions(
        &self,
        menu: &Entity<PermissionsMenu>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let provider = self.effective_model(cx).map(|model| model.instance_id);
        menu.update(cx, |menu, cx| menu.toggle(provider, window, cx));
    }

    /// The mode the next turn runs in, with the open thread's or draft's default.
    fn runtime_modes(&self, cx: &App) -> (RuntimeMode, RuntimeMode) {
        let provider = self.effective_model(cx).map(|model| model.instance_id);
        let session = self.session.read(cx);
        (
            session.compatible_runtime_mode(provider.as_deref(), cx).1,
            session.default_runtime_mode(cx),
        )
    }

    /// Opening focuses the model search, as the web does; closing gives focus back to the editor.
    pub fn set_picker_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_open = open;
        self.close_permissions(cx);
        if !open {
            self.focus(window, cx);
            cx.notify();
            return;
        }
        self.picker_search.update(cx, |search, cx| {
            search.set_value("", window, cx);
            search.focus(window, cx);
        });
        {
            // Opens on Favorites when one of them can be picked, like the web.
            let session = self.session.read(cx);
            let pickable_favorite = session.favorites.iter().any(|(provider, model)| {
                session.usable_providers().any(|usable| {
                    usable.instance_id == *provider
                        && usable.models.iter().any(|option| option.slug == *model)
                })
            });
            self.picker_provider = if pickable_favorite {
                Some(FAVORITES_TAB.to_owned())
            } else {
                self.effective_model(cx).map(|model| model.instance_id)
            };
        }
        cx.notify();
    }

    /// A send failed after the text was cleared: put it back, ahead of anything typed since.
    fn restore_draft(
        &mut self,
        _: &Entity<Session>,
        event: &DraftRestored,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = &event.message;
        // The records of terminal excerpts travel in the message; the draft needs them again.
        let contexts: HashMap<String, serde_json::Value> = message
            .context
            .as_ref()
            .and_then(|context| context["records"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|record| {
                let id = record["contextId"].as_str()?.strip_prefix("terminal_")?;
                Some((id.to_owned(), record.clone()))
            })
            .collect();
        if message.fresh
            && let Selection::Thread(thread) = &event.selection
        {
            self.fresh.insert(thread.clone());
        }
        self.restore(&event.selection, message, contexts, window, cx);
        if self.session.read(cx).selection == event.selection {
            self.list_open_draft(cx);
            if event.focus {
                self.focus(window, cx);
            }
        }
    }

    /// The question the banner shows, with its request id and the question count.
    /// `shouldShowComposerContextStrip`.
    pub fn shows_strip(&self, cx: &App) -> bool {
        match self.session.read(cx).selection {
            Selection::Draft { .. } => true,
            Selection::Thread(_) => {
                self.provider_subagent(cx).is_none()
                    && crate::settings::store::client_read("persistComposerContextStrip", cx)
                        == serde_json::Value::Bool(true)
            }
            _ => false,
        }
    }

    fn active_question(&self, cx: &App) -> Option<(String, Vec<UserInputQuestion>, usize)> {
        let (request_id, questions) = self.pending_question(cx)?;
        let index = self.question_index.min(questions.len().checked_sub(1)?);
        Some((request_id, questions, index))
    }

    /// Follows the pending question: a new one takes the text box (stashing the prompt), and the
    /// prompt comes back once it is answered.
    fn sync_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.pending_question(cx).map(|(request_id, _)| request_id);
        if current == self.question_request {
            return;
        }
        let left = std::mem::replace(&mut self.question_request, current.clone());
        if let Some(answered) = &left {
            self.forget_answers(answered);
        }
        self.drafts.clear();
        self.question_index = 0;
        if left.is_some() {
            let prompt = self.stashed_prompt.take().unwrap_or_default();
            self.set_text(&prompt, window, cx);
        }
        if current.is_some() {
            self.stashed_prompt
                .get_or_insert_with(|| self.input.read(cx).value().to_string());
            self.set_text("", window, cx);
        }
    }

    /// The text box is the shown question's typed answer. Read on every change, render and
    /// submit: a value set in code (`set_value`) emits no change event.
    fn typed_answer(&mut self, cx: &mut Context<Self>) {
        let Some((request_id, questions, index)) = self.active_question(cx) else {
            return;
        };
        if self.question_request.as_ref() != Some(&request_id) {
            return;
        }
        let text = self.input.read(cx).value().to_string();
        let question = &questions[index];
        set_custom_answer(
            question,
            self.drafts.entry(question.id.clone()).or_default(),
            &text,
        );
    }

    /// Checks or picks an option (`value ?? label`) of the shown question; picking clears the
    /// typed answer.
    pub fn choose(&mut self, value: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, questions, index)) = self.active_question(cx) else {
            return;
        };
        let question = &questions[index];
        let draft = self.drafts.entry(question.id.clone()).or_default();
        if toggle_option(question, draft, &value) {
            self.set_text("", window, cx);
        }
        cx.notify();
    }

    /// Picks option `number` (1-based) of the shown question.
    #[cfg(automation)]
    pub fn choose_option(
        &mut self,
        number: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let (_, questions, index) = self.active_question(cx).ok_or("no pending question")?;
        let option = questions[index]
            .options
            .get(number.saturating_sub(1))
            .ok_or("no such option")?;
        let value = option.value.clone().unwrap_or_else(|| option.label.clone());
        self.choose(value, window, cx);
        Ok(())
    }

    fn show_question(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, questions, _)) = self.active_question(cx) else {
            return;
        };
        let Some(question) = questions.get(index) else {
            return;
        };
        let text = self
            .drafts
            .get(&question.id)
            .map(|draft| draft.custom.clone())
            .unwrap_or_default();
        self.question_index = index;
        self.set_text(&text, window, cx);
        cx.notify();
    }

    fn pending_question(&self, cx: &App) -> Option<(String, Vec<UserInputQuestion>)> {
        let model = self.session.read(cx).thread.read(cx);
        let (request, item) = model.detail.as_ref()?.pending_question()?;
        match &item.body {
            TurnItemBody::UserInputRequest { questions, .. } if !questions.is_empty() => {
                Some((request.id.clone(), questions.clone()))
            }
            _ => None,
        }
    }

    /// A question answered by a message, not on a live session, can be put away unanswered.
    fn question_dismissible(&self, cx: &App) -> bool {
        let model = self.session.read(cx).thread.read(cx);
        let pending = (model.detail.as_ref()).and_then(|detail| detail.pending_question());
        pending.is_some_and(|(request, item)| {
            matches!(request.response_capability, ResponseCapability::Message(_))
                || matches!(&item.body, TurnItemBody::UserInputRequest { extra, .. }
                    if extra.get("responseMode").and_then(serde_json::Value::as_str) == Some("message"))
        })
    }

    fn pending_approval(&self, cx: &App) -> bool {
        let model = self.session.read(cx).thread.read(cx);
        model.detail.as_ref().is_some_and(|detail| {
            detail
                .pending_cards()
                .any(|(request, _)| !request.is_question())
        })
    }

    fn is_running(&self, cx: &App) -> bool {
        let model = self.session.read(cx).thread.read(cx);
        model.busy
            || model
                .detail
                .as_ref()
                .is_some_and(|d| d.activity_run().is_some())
    }

    /// Enter or the primary button: answer the pending question (or go to its next one), or
    /// send the prompt. The text stays until the send is on its way, and comes back if it fails.
    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_as(Intent::Foreground, window, cx);
    }

    /// The "Send shortcut" setting: Enter may only start a new line, always or in a prompt that
    /// has several (`composerRequiresModifier`).
    fn needs_modifier(&self, cx: &mut Context<Self>) -> bool {
        match crate::settings::store::client_value("sendShortcut", cx).as_str() {
            Some("mod-enter") => true,
            Some("mod-enter-multiline") => self.input.read(cx).value().contains('\n'),
            _ => false,
        }
    }

    /// The commands a key may run in the text box; true when it did.
    fn send_key(
        &mut self,
        keystroke: &gpui_kit::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let modifiers = keystroke.modifiers;
        if !modifiers.modified() {
            return false;
        }
        let draft = matches!(self.session.read(cx).selection, Selection::Draft { .. });
        let running = self.is_running(cx);
        let empty = self.input.read(cx).value().is_empty() && self.attached(cx).is_empty();
        let needs_modifier = self.needs_modifier(cx);
        let command = crate::keybindings::composer_command(
            keystroke,
            |condition| match condition {
                "composerFocus" | "editableFocus" => true,
                "composerEmpty" => empty,
                "draftThreadRoute" => draft,
                "turnRunning" => running,
                "composerRequiresModifier" => needs_modifier,
                "isMac" => cfg!(target_os = "macos"),
                _ => false,
            },
            cx,
        );
        let intent = match command.as_deref() {
            Some("composer.sendAlternate") if running => Intent::Alternate,
            Some("composer.sendBackground") if draft => Intent::Background,
            Some("composer.sendAndNewThread") if !draft => Intent::Background,
            Some("composer.sendAndNextThread") if !draft => Intent::Next,
            Some("thread.editQueuedMessage") => {
                return self.input.read(cx).cursor() == 0 && self.edit_latest(window, cx);
            }
            Some("thread.steerQueuedMessage") if self.steer_next(cx) => return true,
            Some(command) if command != "thread.steerQueuedMessage" => return false,
            _ if keystroke.key != "enter" || modifiers.shift || modifiers.alt => return false,
            _ => Intent::Foreground,
        };
        self.submit_as(intent, window, cx);
        true
    }

    fn pressed_enter(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.needs_modifier(cx) && !secondary {
            if self.edit_list(lists::enter, window, cx) {
                return;
            }
            self.input
                .update(cx, |input, cx| input.insert("\n", window, cx));
            return;
        }
        self.submit_as(Intent::Foreground, window, cx);
    }

    /// On an empty composer the alternate send goes for the next queued message.
    pub fn submit_as(&mut self, intent: Intent, window: &mut Window, cx: &mut Context<Self>) {
        let other = intent == Intent::Alternate;
        let session = self.session.read(cx);
        // A new thread is being launched from this draft; one send makes one thread.
        if session.thread.read(cx).busy {
            return;
        }
        let text = self.input.read(cx).value().to_string();
        if self.editing.is_none()
            && let Some(prompt) = crate::session::side_chat::parse_command(&text)
            && self.submit_side_chat(prompt, window, cx)
        {
            return;
        }
        if text.trim().eq_ignore_ascii_case("/usage-limits") && self.usage_limits_offered(cx) {
            if self.open_usage_limits(cx) {
                self.set_text("", window, cx);
            }
            return;
        }
        self.typed_answer(cx);
        if let Some((request_id, questions, index)) = self.active_question(cx) {
            if self.session.read(cx).responding.contains(&request_id) {
                return;
            }
            if index + 1 < questions.len() {
                if self.answers_ready(&request_id)
                    && build_answers(&questions[index..=index], &self.drafts).is_some()
                {
                    self.show_question(index + 1, window, cx);
                }
                return;
            }
            let Some(answers) = build_answers(&questions, &self.drafts) else {
                return;
            };
            if !self.answers_ready(&request_id) {
                return;
            }
            let attachments = self.answer_attachments(&request_id);
            self.session.update(cx, |session, cx| {
                session.answer(request_id, answers, attachments, cx);
            });
            return;
        }
        let text = self.input.read(cx).value().trim().to_owned();
        if text.is_empty() && self.attached(cx).is_empty() {
            if other {
                self.steer_next(cx);
            } else {
                self.resume(cx);
            }
            return;
        }
        if self.send_block(cx).is_some() {
            return;
        }
        if text.eq_ignore_ascii_case("/clear")
            && self.editing.is_none()
            && self.reply.is_none()
            && self.attached(cx).is_empty()
            && self.fresh_offered(cx)
        {
            self.set_fresh(true, cx);
            self.set_text("", window, cx);
            return;
        }
        if !self.attachments_ready(cx) {
            if self.session.read(cx).can_send() {
                self.hold(intent, window, cx);
            }
            return;
        }
        if self.editing.is_none() && !self.placed(intent, window, cx) {
            return;
        }
        let model = self.effective_model(cx);
        let message = Outgoing {
            context: self.message_context(&text, cx),
            attachments: self.attached(cx).to_vec(),
            reply: self.reply.clone(),
            fresh: self.is_fresh(cx),
            compact: self.compacts_before(&text, cx),
            delivery: self.session.read(cx).delivery(other, cx),
            text,
        };
        if self.editing.is_some() {
            self.save_edit(message, window, cx);
            return;
        }
        let sent = self
            .session
            .update(cx, |session, cx| session.send(message, model, intent, cx));
        if sent {
            // Before the text: its references leave with it, and would park their files.
            self.take_attachments(cx);
            self.reply = None;
            self.set_fresh(false, cx);
            self.set_text("", window, cx);
        }
    }

    /// Whether the message can go from the machine it is on. A new thread the app places looks
    /// for the best machine first and is sent from there, unless it was changed meanwhile.
    fn placed(&mut self, intent: Intent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match std::mem::take(&mut self.placing) {
            Placing::Done => return true,
            Placing::Running(task) => {
                self.placing = Placing::Running(task);
                return false;
            }
            Placing::Idle => {}
        }
        let wait = match self.session.update(cx, Session::balance_before_send) {
            BeforeSend::Ready => return true,
            BeforeSend::Refused => return false,
            BeforeSend::Wait(wait) => wait,
        };
        let text = self.input.read(cx).value();
        self.placing = Placing::Running(cx.spawn_in(window, async move |this, cx| {
            let ready = wait.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.placing = Placing::Idle;
                if ready && this.input.read(cx).value() == text {
                    this.placing = Placing::Done;
                    this.submit_as(intent, window, cx);
                    this.placing = Placing::Idle;
                }
            });
        }));
        false
    }

    /// `/side`, which beats an open question. `false` where side chats are unavailable while one
    /// is answered: there the text can still be a literal answer.
    fn submit_side_chat(
        &mut self,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let answering = self.active_question(cx).is_some();
        let context = self.message_context(&prompt, cx);
        let attachments = self.attached(cx).to_vec();
        let blocked = match self.session.read(cx).side_chat_blocked(cx) {
            Some(_) if answering => return false,
            None if answering && (context.is_some() || !attachments.is_empty()) => {
                Some(t("Remove the attachments and context, then send it again."))
            }
            blocked => blocked,
        };
        if let Some(reason) = blocked {
            crate::toast::show(
                crate::toast::Toast::new(crate::toast::Kind::Warning, t("Side chat not started"))
                    .description(reason),
                cx,
            );
            return true;
        }
        if !self.session.read(cx).can_send() {
            return true;
        }
        if !self.attachments_ready(cx) {
            self.hold(Intent::Foreground, window, cx);
            return true;
        }
        let model = self.effective_model(cx);
        let message = (!prompt.is_empty() || !attachments.is_empty()).then_some((
            Outgoing {
                text: prompt,
                context,
                attachments,
                reply: self.reply.clone(),
                fresh: false,
                compact: false,
                delivery: Delivery::Auto,
            },
            model,
        ));
        self.session
            .update(cx, |session, cx| session.start_side_chat(message, cx));
        if !answering {
            self.take_attachments(cx);
            self.reply = None;
        }
        self.set_text("", window, cx);
        true
    }

    /// "Send into the current turn", for the first queued message; false when there is none.
    fn steer_next(&mut self, cx: &mut Context<Self>) -> bool {
        self.session.update(cx, |session, cx| {
            let model = session.thread.read(cx);
            let Some(detail) = &model.detail else {
                return false;
            };
            let queue = Queue::of(detail);
            let Some(first) = queue.runs.first() else {
                return false;
            };
            let run = queue.can_send(first).then(|| first.run.id.clone());
            if let Some(run) = run.filter(|_| session.can_send()) {
                session.send_queued(&run, cx, |_| {});
            }
            true
        })
    }

    pub fn interrupt(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, Session::interrupt);
    }

    /// Whether an empty composer offers Resume; `Some(true)` while that is on its way.
    fn resume_state(&self, cx: &App) -> Option<bool> {
        let session = self.session.read(cx);
        let state = session.resume_state(cx).filter(|_| {
            self.editing.is_none() && self.attached(cx).is_empty() && !self.is_running(cx)
        });
        state.filter(|_| self.input.read(cx).value().trim().is_empty())
    }

    fn resume(&mut self, cx: &mut Context<Self>) {
        if self.resume_state(cx) != Some(false) || self.send_block(cx).is_some() {
            return;
        }
        let model = self.effective_model(cx);
        self.session
            .update(cx, |session, cx| session.resume(model, cx));
    }

    /// `(provider, model)` for a selection, from the server's catalog.
    fn catalog<'a>(
        session: &'a Session,
        selection: &ModelSelection,
    ) -> Option<(&'a ServerProvider, &'a ServerProviderModel)> {
        let provider = session
            .providers
            .iter()
            .find(|provider| provider.instance_id == selection.instance_id)?;
        let model = provider
            .models
            .iter()
            .find(|model| model.slug == selection.model)?;
        Some((provider, model))
    }

    fn editor(&self, cx: &Context<Self>) -> Textarea {
        let session = self.session.clone();
        let composer = cx.entity().downgrade();
        let attached = self.attachment_chips(cx);
        let ticked = composer.clone();
        Textarea::new(&self.input)
            .on_token_click(move |event, window, cx| {
                if let Some(rich::Sign::Task(done)) = rich::Sign::of(event.token()) {
                    let range = event.range();
                    let _ = ticked.update(cx, |this, cx| this.tick_task(range, !done, window, cx));
                }
            })
            .token(move |token, _, cx| {
                let label = token.token().label().to_string();
                if let Some(sign) = rich::Sign::of(token.token()) {
                    return sign.render(theme(cx));
                }
                let Some(chip) = crate::chips::Chip::from_id(token.token().id()) else {
                    return div().child(label).into_any_element();
                };
                if let crate::chips::Chip::Attachment { id, .. } = &chip
                    && let Some(attachment) = attached.get(id)
                {
                    return attachments::draft_chip(attachment, composer.clone(), cx);
                }
                let palette = theme(cx).clone();
                crate::chips::render(&chip, &label, session.read(cx), &palette)
            })
            .appearance(false)
            .bordered(false)
            .xsmall()
            .font_family(crate::prefs::composer_font())
            .text_size(prompt_size())
            .text_sm()
            .line_height(body_line())
    }

    fn question_banner(
        &self,
        request_id: &str,
        questions: &[UserInputQuestion],
        index: usize,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let question = &questions[index];
        let draft = self.drafts.get(&question.id);
        let multi = question.multi_select == Some(true);
        let folded = self.folded_question.as_ref() == Some(&question.id);
        let id = question.id.clone();
        let row_hover = theme.foreground.opacity(0.05);
        let dismiss = self.question_dismissible(cx).then(|| {
            let request_id = request_id.to_owned();
            let hover = theme.accent;
            div()
                .id("dismiss-question")
                .flex()
                .size(dp(24.))
                .items_center()
                .justify_center()
                .rounded(radius())
                .hover(move |style| style.bg(hover))
                .tip(t("Dismiss question without answering"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.session.update(cx, |session, cx| {
                        session.dismiss_question(request_id.clone(), cx);
                    });
                }))
                .child(icon("x", dp(14.), theme.muted_foreground))
        });
        let banner = banner(theme.border, theme.card)
            .flex()
            .flex_col()
            .px(dp(3.))
            .pt(dp(3.))
            .pb(dp(20.))
            .child(
                div()
                    .id("question-header")
                    .flex()
                    .items_center()
                    .h(dp(36.))
                    .pl(dp(22.))
                    .pr_4()
                    .rounded(dp(12.))
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(move |style| style.bg(row_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.folded_question = (!folded).then(|| id.clone());
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .when(folded, |header| header.max_w(relative(0.5)).truncate())
                                    .child(question.header.clone()),
                            )
                            .when(folded, |line| {
                                line.child(
                                    div()
                                        .mx_1()
                                        .text_color(theme.muted_foreground.opacity(0.4))
                                        .child("·"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(theme.secondary_label)
                                        .child(question.question.clone()),
                                )
                            }),
                    )
                    .when(questions.len() > 1, |row| {
                        row.child(format!("{}/{}", index + 1, questions.len()))
                    })
                    .child(
                        div()
                            .flex()
                            .size(dp(24.))
                            .items_center()
                            .justify_center()
                            .child(icon(
                                if folded { "chevron-up" } else { "chevron-down" },
                                dp(14.),
                                theme.muted_foreground,
                            )),
                    )
                    .children(dismiss),
            );
        if folded {
            return banner.into_any_element();
        }
        let banner = banner.child(
            div()
                .pl(dp(22.))
                .pr_4()
                .pt(dp(2.))
                .pb(dp(6.))
                .text_sm()
                .line_height(dp(22.75))
                .text_color(theme.foreground.opacity(0.85))
                .child(question.question.clone()),
        );
        let locked = self.session.read(cx).grants.deny("orchestration:operate");
        let mut options = div().flex().flex_col().pl_4().pr_4().pb_1();
        for (number, option) in question.options.iter().enumerate() {
            let value = option.value.clone().unwrap_or_else(|| option.label.clone());
            let selected = is_option_selected(question, draft, &value);
            let hover = theme.muted.opacity(0.3);
            options = options.child(
                div()
                    .id(SharedString::from(format!(
                        "option-{}-{number}",
                        question.id
                    )))
                    .flex()
                    .items_start()
                    .gap(dp(10.))
                    .rounded(dp(6.))
                    .py(dp(6.))
                    .pl(dp(6.))
                    .when(locked, |row| row.opacity(0.5))
                    .text_color(if selected {
                        theme.foreground
                    } else {
                        theme.foreground.opacity(0.7)
                    })
                    .when(!locked, |row| {
                        row.cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.choose(value.clone(), window, cx);
                            }))
                    })
                    .child(radio(selected, multi, theme).mt(dp(2.)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(dp(2.))
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(dp(20.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(option.label.clone()),
                            )
                            .children(
                                (!option.description.is_empty()
                                    && option.description != option.label)
                                    .then(|| {
                                        div()
                                            .text_size(dp(11.))
                                            .line_height(dp(16.))
                                            .text_color(theme.secondary_label)
                                            .child(option.description.clone())
                                    }),
                            ),
                    )
                    .child(crate::settings::widgets::kbd(
                        (number + 1).to_string(),
                        theme,
                    )),
            );
        }
        banner.child(options).into_any_element()
    }

    /// The composer banner for a connection that is down (`useSystemComposerBanners`): "is
    /// reconnecting" after a grace period, "is offline" once the client gave up.
    fn connection_banner(
        &self,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<(gpui_kit::Div, Tint)> {
        let session = self.session.read(cx);
        let label = session.environment_label().to_owned();
        let mut tint = Tint::of(theme.warning, 0.28, theme);
        let (title, action) = match &session.status {
            ConnectionStatus::Connecting | ConnectionStatus::Reconnecting { .. }
                if session.reconnect_warning =>
            {
                (
                    tr!("{environment} is reconnecting", environment = label),
                    t("Retry now"),
                )
            }
            ConnectionStatus::Blocked(failure) => {
                tint = Tint::of(theme.destructive, 0.32, theme);
                let title = if failure.cause == Some(FailureCause::ApprovalPending) {
                    tr!(
                        "{environment} is waiting to approve this device",
                        environment = label
                    )
                } else {
                    tr!("{environment} is offline", environment = label)
                };
                (title, t("Reconnect"))
            }
            _ => return None,
        };
        let description = (session.diagnosis())
            .map(|diagnosis| diagnosis.headline)
            .or_else(|| session.failure().map(|failure| failure.to_string()))
            .unwrap_or_default();
        let key = session.key;
        let disconnect = (session.long_away && key != session.primary().key).then(|| {
            notice_button("disconnect-server", t("Disconnect server"), theme)
                .rounded_tr(radius())
                .tip(t(
                    "Hide this server's threads. Switch it on again in Environments.",
                ))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.session.update(cx, |session, cx| {
                        session.set_machine_enabled(key, false, cx);
                    });
                }))
        });
        let retry = notice_button("reconnect", action, theme).on_click(cx.listener(
            move |this, _, _, cx| {
                this.session
                    .update(cx, |session, cx| session.retry(key, cx));
            },
        ));
        let actions = div()
            .flex()
            .flex_none()
            .gap_1()
            .children(disconnect)
            .child(retry);
        Some((
            notice_row("wifi-off", title, description, actions, theme),
            tint,
        ))
    }

    /// Whether `/clear` can start a fresh session on the next message.
    fn fresh_offered(&self, cx: &App) -> bool {
        let session = self.session.read(cx);
        session.supports("freshContext")
            && session
                .thread
                .read(cx)
                .detail
                .as_ref()
                .is_some_and(|detail| {
                    detail.pending_question().is_none()
                        && detail
                            .rows
                            .iter()
                            .any(|row| matches!(row.item.body, TurnItemBody::UserMessage { .. }))
                })
            && !self.pending_approval(cx)
    }

    fn open_thread(&self, cx: &App) -> Option<ThreadId> {
        match &self.session.read(cx).selection {
            Selection::Thread(id) => Some(id.clone()),
            _ => None,
        }
    }

    fn set_fresh(&mut self, fresh: bool, cx: &mut Context<Self>) {
        if let Some(thread) = self.open_thread(cx) {
            if fresh {
                self.fresh.insert(thread);
            } else {
                self.fresh.remove(&thread);
            }
            cx.notify();
        }
    }

    fn is_fresh(&self, cx: &App) -> bool {
        self.open_thread(cx)
            .is_some_and(|thread| self.fresh.contains(&thread))
            && self.fresh_offered(cx)
    }

    /// `replyToResponse`: an open question owns the composer, and its answer carries no reply.
    fn reply_to(
        &mut self,
        record: &serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_question(cx).is_some() {
            crate::toast::show(
                crate::toast::Toast::new(
                    crate::toast::Kind::Warning,
                    t("The composer is not ready"),
                )
                .description(t(
                    "Try replying after the connection or pending input is resolved.",
                )),
                cx,
            );
            return;
        }
        self.reply = Some(record.clone());
        self.focus(window, cx);
        cx.notify();
    }

    /// The notices on the card (`ComposerBannerStack`): attached they join edge to edge over
    /// it, `detached` each is a card of its own.
    fn notices(&self, detached: bool, theme: &Theme, cx: &Context<Self>) -> Vec<gpui_kit::Div> {
        let mut notices = Vec::new();
        let mut attach = |row: gpui_kit::Div, tint: Tint| {
            if detached {
                let card = banner(tint.edge, tint.surface).mx_0().mb_0().pb(dp(5.));
                notices.push(card.rounded(dp(16.)).child(row));
                return;
            }
            notices.push(
                banner(tint.edge, tint.surface)
                    .when(!notices.is_empty(), |joined| {
                        joined.rounded_none().border_t_0().pt(dp(6.))
                    })
                    .child(row),
            );
        };
        // The machine's come first, then what needs the user (`ComposerBannerGroup`).
        if let Some((row, tint)) = self.recovery_notice(theme, cx) {
            attach(row, tint);
        }
        if let Some((row, tint)) = self.connection_banner(theme, cx) {
            attach(row, tint);
        }
        let plain = Tint::none(theme);
        for row in [
            self.fallback_notice(theme, cx),
            self.limits_notice(theme, cx),
        ] {
            if let Some(row) = row {
                attach(row, plain);
            }
        }
        if let Some((row, tint)) = self.clone_notice(theme, cx) {
            attach(row, tint);
        }
        let answering = self.active_question(cx).is_some();
        if !answering && self.is_fresh(cx) {
            attach(
                notice_row(
                    "eraser",
                    t("Your next message starts a fresh session"),
                    t("The agent won't see earlier messages in this thread."),
                    notice_dismiss("keep-session", t("Keep the current session"), theme)
                        .on_click(cx.listener(|this, _, _, cx| this.set_fresh(false, cx))),
                    theme,
                ),
                plain,
            );
        }
        if let Some(label) = self.held_banner(cx) {
            attach(attachments::held_row(label, theme, cx), plain);
        }
        if let Some((row, tint)) = self.handoff_notice(theme, cx) {
            attach(row, tint);
        }
        if let Some(record) = self.reply.as_ref().filter(|_| !answering) {
            let title = match crate::reply::subagents(record) {
                Some(titles) => tr!("Replying to {titles}", titles),
                None => t("Replying to").into(),
            };
            let (session, target, ink) = (self.session.clone(), record.clone(), theme.foreground);
            attach(
                notice_row(
                    "reply",
                    title,
                    div()
                        .id("reply-source")
                        .truncate()
                        .cursor_pointer()
                        .hover(move |style| style.text_color(ink))
                        .child(crate::reply::preview(record))
                        .on_click(move |_, _, cx| crate::reply::show(&target, &session, cx)),
                    notice_dismiss("cancel-reply", t("Cancel reply"), theme).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.reply = None;
                            cx.notify();
                        },
                    )),
                    theme,
                ),
                plain,
            );
        }
        if let Some(row) = self.mismatch_notice(theme, cx) {
            attach(row, plain);
        }
        notices
    }

    /// `showProviderUnavailable`: the machine has answered, and nothing there can take a turn.
    fn lacks_provider(&self, cx: &App) -> bool {
        let session = self.session.read(cx);
        !session.server_config.is_null() && session.usable_providers().next().is_none()
    }

    /// What stands in the model picker's place then: the way to the first provider that can be
    /// set up.
    fn no_provider(&self, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let can_set_up = self.session.read(cx).providers.iter().any(|provider| {
            let setup = provider.extra.get("setup");
            let offers = |name: &str| setup.is_some_and(|setup| setup[name] == true);
            provider.driver == "antigravity" || offers("canAuthenticate") || offers("canInstall")
        });
        let hover = theme.accent;
        div()
            .id("no-provider")
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(6.))
            .h(dp(28.))
            .px_2()
            .rounded(radius())
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground.opacity(0.8))
            .child(icon("circle-alert", dp(16.), theme.foreground.opacity(0.8)))
            .child(if can_set_up {
                t("Open provider settings")
            } else {
                t("No provider available")
            })
            .when(!can_set_up, |control| control.opacity(0.64))
            .when(can_set_up, |control| {
                control
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.session.update(cx, |_, cx| {
                            cx.emit(crate::session::OpenSettings("/settings/providers"));
                        });
                    }))
            })
            .into_any_element()
    }

    fn model_picker(&self, theme: &Theme, window: &Window, cx: &Context<Self>) -> AnyElement {
        let session = self.session.read(cx);
        let current = self.effective_model(cx);
        let tab = self
            .picker_provider
            .clone()
            .or_else(|| current.as_ref().map(|model| model.instance_id.clone()));
        let query = self.picker_search.read(cx).value().trim().to_lowercase();
        let search_focused = self
            .picker_search
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let hover = theme.foreground.opacity(0.09);
        let rail_hover = theme.foreground.opacity(0.1);
        let (mode_label, mode_icon) = crate::ui::runtime_mode_label(self.runtime_modes(cx).0);
        let permissions_open = self.picker_permissions.read(cx).open;

        let mut rail = div()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .w(dp(45.))
            .p_1()
            .bg(theme.muted.opacity(0.3))
            .border_r_1()
            .border_color(theme.border.opacity(0.7))
            .child({
                let selected = tab.as_deref() == Some(FAVORITES_TAB);
                div()
                    .id("rail-favorites")
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(dp(36.))
                    .rounded(dp(6.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rail_hover))
                    .child(icon("star-filled", dp(20.), theme.foreground))
                    .when(selected, |item| item.child(rail_indicator(theme)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.picker_provider = Some(FAVORITES_TAB.to_owned());
                        cx.notify();
                    }))
            })
            .child(div().w_full().h(px(1.)).bg(theme.border.opacity(0.7)));
        for provider in session.usable_providers() {
            let selected = tab.as_deref() == Some(provider.instance_id.as_str());
            let id = provider.instance_id.clone();
            rail = rail.child(
                div()
                    .id(SharedString::from(format!("rail-{id}")))
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(dp(36.))
                    .rounded(dp(6.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rail_hover))
                    .child(provider_icon(
                        &provider.instance_id,
                        session,
                        dp(20.),
                        theme,
                    ))
                    .when(selected, |item| item.child(rail_indicator(theme)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.picker_provider = Some(id.clone());
                        cx.notify();
                    })),
            );
        }
        rail = rail.child(div().flex_1()).child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(dp(36.))
                .child(icon("plus", dp(18.), theme.muted_foreground)),
        );

        // `sortProviderModelItems`: Favorites lists every starred model in provider order; a
        // provider tab puts its starred models first.
        let mut models: Vec<_> = match tab.as_deref() {
            Some(FAVORITES_TAB) => session
                .usable_providers()
                .flat_map(|provider| provider.models.iter().map(move |model| (provider, model)))
                .filter(|(provider, model)| session.is_favorite(&provider.instance_id, &model.slug))
                .collect(),
            Some(id) => session
                .providers
                .iter()
                .filter(|provider| provider.instance_id == id)
                .flat_map(|provider| provider.models.iter().map(move |model| (provider, model)))
                .collect(),
            None => Vec::new(),
        };
        if tab.as_deref() != Some(FAVORITES_TAB) {
            models.sort_by_key(|(provider, model)| {
                !session.is_favorite(&provider.instance_id, &model.slug)
            });
        }
        let favorites_tab = tab.as_deref() == Some(FAVORITES_TAB);
        let mut rows = div()
            .id("model-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_3()
            .pt(dp(10.))
            .pb_1()
            .gap(dp(2.));
        {
            for (provider, model) in models
                .into_iter()
                .filter(|(_, model)| query.is_empty() || model.name.to_lowercase().contains(&query))
            {
                let favorite = session.is_favorite(&provider.instance_id, &model.slug);
                let group = SharedString::from(format!(
                    "model-row-{}-{}",
                    provider.instance_id, model.slug
                ));
                let star_target = (provider.instance_id.clone(), model.slug.clone());
                let selection = ModelSelection::new(&provider.instance_id, &model.slug);
                let selected = current.as_ref().is_some_and(|current| {
                    current.instance_id == selection.instance_id && current.model == selection.model
                });
                rows = rows.child(
                    div()
                        .id(SharedString::from(format!(
                            "model-{}-{}",
                            provider.instance_id, model.slug
                        )))
                        .group(group.clone())
                        .flex()
                        .items_center()
                        .gap_2()
                        .h(dp(32.))
                        .px_2()
                        .rounded(dp(4.))
                        .text_sm()
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_model(selection.clone(), cx);
                        }))
                        .child(provider_icon(
                            &provider.instance_id,
                            session,
                            dp(16.),
                            theme,
                        ))
                        .child(div().truncate().child(model.name.clone()))
                        .children(selected.then(|| icon("check", dp(14.), theme.muted_foreground)))
                        .child(div().flex_1())
                        .child(
                            // `size-3` star in an `icon-xs` ghost button: filled amber when
                            // starred, otherwise (and always in Favorites) only on row hover.
                            div()
                                .id("favorite")
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(dp(24.))
                                .rounded(dp(6.))
                                .hover(move |style| style.bg(hover))
                                .when(!favorite || favorites_tab, |button| {
                                    button
                                        .invisible()
                                        .group_hover(group, gpui_kit::StyleRefinement::visible)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    let (provider, model) = &star_target;
                                    this.session.update(cx, |session, cx| {
                                        session.toggle_favorite(provider, model, cx);
                                    });
                                }))
                                .child(if favorite {
                                    icon("star-filled", dp(12.), theme.warning)
                                } else {
                                    icon("star", dp(12.), theme.muted_foreground)
                                }),
                        ),
                );
            }
        }
        let list = div()
            .flex()
            .flex_col()
            .w(dp(315.))
            // `ComboboxSearchInput`: an underline that takes the ring colour while focused.
            .child(
                div().flex_none().px_3().pt(dp(9.)).child(
                    div()
                        .relative()
                        .pb(dp(6.))
                        .border_b_1()
                        .border_color(if search_focused {
                            theme.primary
                        } else {
                            theme.border.opacity(0.7)
                        })
                        .child(div().absolute().top(dp(5.)).left_0().child(icon(
                            "search",
                            dp(16.),
                            theme.muted_foreground.opacity(0.55),
                        )))
                        .child(
                            div().flex().items_center().h(dp(26.)).child(
                                Input::new(&self.picker_search)
                                    .appearance(false)
                                    .xsmall()
                                    .pl(dp(20.))
                                    .pr_0()
                                    .text_sm(),
                            ),
                        ),
                ),
            )
            .child(rows);

        let effort = current
            .as_ref()
            .and_then(|selection| Self::catalog(session, selection))
            .and_then(|(_, model)| effort_descriptor(model).map(|options| (model, options)));
        let model_short = current
            .as_ref()
            .and_then(|selection| Self::catalog(session, selection))
            .map(|(provider, model)| {
                crate::model_name::trigger_name(
                    &model.name,
                    model.short_name.as_deref(),
                    &provider.driver,
                )
            })
            .unwrap_or_default();
        let mut effort_column = div()
            .flex()
            .flex_col()
            .w(dp(192.))
            .border_l_1()
            .border_color(theme.border.opacity(0.7))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_start()
                    .pt(px(1.))
                    .h(dp(33.))
                    .mt(dp(9.))
                    .mb_px()
                    .mx_3()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.7))
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(match &effort {
                                Some((_, (label, _))) => label.clone(),
                                None => t("Effort").into(),
                            }),
                    )
                    .child(
                        div()
                            .mt(dp(2.))
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(model_short),
                    ),
            );
        match effort {
            Some((_, (_, options))) => {
                let chosen = current.as_ref().and_then(chosen_effort);
                let mut list = div()
                    .flex()
                    .flex_col()
                    .gap(dp(2.))
                    .px_2()
                    .pt(dp(10.))
                    .pb(dp(6.));
                for (index, (id, label, is_default)) in options.into_iter().enumerate() {
                    let selected = chosen.as_deref().map_or(is_default, |chosen| chosen == id);
                    list = list.child(
                        div()
                            .id(("effort", index))
                            .flex()
                            .items_center()
                            .gap_2()
                            .h(dp(32.))
                            .px_2()
                            .rounded(dp(4.))
                            .text_sm()
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |this, _, _, cx| this.pick_effort(&id, cx)))
                            .child(div().flex_1().min_w_0().truncate().child(label))
                            .children(selected.then(|| icon("check", dp(14.), theme.foreground)))
                            .children((is_default && !selected).then(|| {
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground.opacity(0.7))
                                    .child(crate::i18n::meaning(0x32cf_7644_d9c2_ba41, "Default"))
                            })),
                    );
                }
                effort_column = effort_column.child(list);
            }
            None => {
                // `NoEffortRow`.
                effort_column = effort_column.child(
                    div().px_2().pt(dp(10.)).child(
                        div()
                            .flex()
                            .items_center()
                            .h(dp(32.))
                            .px_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(t("No effort levels")),
                    ),
                );
            }
        }

        div()
            .id("model-picker")
            .flex()
            .flex_col()
            .w(dp(554.))
            .h(dp(393.))
            .rounded(radius())
            .border_1()
            .border_color(theme.border)
            .bg(theme.glass)
            .overflow_hidden()
            .shadow_lg()
            .map(crate::ui::css_blur)
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.picker_open = false;
                cx.notify();
            }))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.set_picker_open(false, window, cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(rail)
                    .child(list)
                    .child(effort_column),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .items_center()
                    .h(dp(45.))
                    .px_3()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .relative()
                            .child(
                                div()
                                    .id("picker-permissions")
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .h(dp(28.))
                                    .px_2()
                                    .rounded(dp(6.))
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .cursor_pointer()
                                    .when(permissions_open, |button| button.bg(hover))
                                    .hover(move |style| style.bg(hover))
                                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                        let hovered = *hovered;
                                        this.picker_permissions
                                            .update(cx, |menu, _| menu.over_trigger = hovered);
                                    }))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let menu = this.picker_permissions.clone();
                                        this.toggle_permissions(&menu, window, cx);
                                    }))
                                    .child(icon(mode_icon, dp(14.), theme.muted_foreground))
                                    .child(mode_label)
                                    .child(icon("chevron-up", dp(12.), theme.muted_foreground)),
                            )
                            .when(permissions_open, |anchor| {
                                anchor.child(
                                    deferred(
                                        div()
                                            .absolute()
                                            .bottom(dp(32.))
                                            .right_0()
                                            .child(self.picker_permissions.clone()),
                                    )
                                    .with_priority(2),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }
}

/// One effort option: `(id, label, is_default)`.
type EffortOption = (String, String, bool);

fn effort_id(model: &ServerProviderModel) -> Option<&str> {
    let descriptors = model.capabilities.as_ref()?.option_descriptors.as_ref()?;
    descriptors.iter().find_map(|descriptor| match descriptor {
        ProviderOptionDescriptor::Select { id, .. }
            if id == "reasoningEffort" || id == "effort" =>
        {
            Some(id.as_str())
        }
        _ => None,
    })
}

/// The model's effort picker: header label and options.
fn effort_descriptor(model: &ServerProviderModel) -> Option<(String, Vec<EffortOption>)> {
    model
        .capabilities
        .as_ref()?
        .option_descriptors
        .as_ref()?
        .iter()
        .find_map(|descriptor| match descriptor {
            ProviderOptionDescriptor::Select {
                id, label, options, ..
            } if id == "reasoningEffort" || id == "effort" => Some((
                label.clone(),
                options
                    .iter()
                    .map(|option| {
                        (
                            option.id.clone(),
                            option.label.clone(),
                            option.is_default == Some(true),
                        )
                    })
                    .collect(),
            )),
            _ => None,
        })
}

/// The effort as rising bars (`EffortGlyph`).
#[derive(Clone, Copy)]
struct EffortBars {
    count: usize,
    filled: usize,
    named: bool,
}

/// `resolveEffortGlyph`: one bar per ordinary level, an off level as none filled.
fn effort_glyph(model: &ServerProviderModel, chosen: Option<String>) -> Option<EffortBars> {
    let descriptors = model.capabilities.as_ref()?.option_descriptors.as_ref()?;
    let (options, extra) = descriptors.iter().find_map(|descriptor| match descriptor {
        ProviderOptionDescriptor::Select {
            id, options, extra, ..
        } if id == "reasoningEffort" || id == "effort" => Some((options, extra)),
        _ => None,
    })?;
    let injected = extra.get("promptInjectedValues").and_then(|v| v.as_array());
    let special = |id: &str| {
        matches!(id, "ultracode" | "max" | "default" | "ultra")
            || injected.is_some_and(|ids| ids.iter().any(|value| value.as_str() == Some(id)))
    };
    let off = |id: &str| matches!(id, "off" | "none");
    let current = chosen.or_else(|| {
        let default = options
            .iter()
            .find(|option| option.is_default == Some(true));
        default.map(|option| option.id.clone())
    })?;
    let mut levels: Vec<&str> = options.iter().map(|option| option.id.as_str()).collect();
    levels.retain(|id| !special(id));
    if !(2..=7).contains(&levels.len()) {
        return None;
    }
    if levels.last().is_some_and(|id| off(id)) {
        levels.reverse();
    }
    let from_off = off(levels[0]);
    let count = levels.len() - usize::from(from_off);
    if special(&current) {
        return Some(EffortBars {
            count,
            filled: count,
            named: true,
        });
    }
    let index = levels.iter().position(|id| *id == current)?;
    Some(EffortBars {
        count,
        filled: index + usize::from(!from_off),
        named: false,
    })
}

impl EffortBars {
    const HIGHEST: f32 = 12.;

    fn width(self) -> f32 {
        4. * self.count as f32 - 2.
    }

    fn draw(self, color: gpui_kit::Hsla) -> gpui_kit::Div {
        let step = (Self::HIGHEST / 2. / self.count.saturating_sub(1).max(1) as f32)
            .round()
            .max(1.);
        div()
            .flex()
            .flex_none()
            .items_end()
            .self_center()
            .gap(dp(2.))
            .h(dp(14.))
            .pb(dp(2.))
            .children((0..self.count).map(|index| {
                let below = (self.count - 1 - index) as f32;
                div()
                    .w(dp(2.))
                    .h(dp(Self::HIGHEST - below * step))
                    .bg(color.opacity(if index < self.filled { 1. } else { 0.4 }))
            }))
    }
}

fn chosen_effort(selection: &ModelSelection) -> Option<String> {
    selection.options.as_ref()?.iter().find_map(|option| {
        match (&option.value, option.id.as_str()) {
            (OptionValue::String(value), "reasoningEffort" | "effort") => Some(value.clone()),
            _ => None,
        }
    })
}

/// `ModelSwitchRow`: what a message changed of the thread's model and effort, "5.2 low → 6 high".
pub fn model_switch(change: &serde_json::Value, providers: &[ServerProvider]) -> Option<String> {
    let side = |name: &str| {
        let selection: ModelSelection = serde_json::from_value(change[name].clone()).ok()?;
        let provider = providers
            .iter()
            .find(|provider| provider.instance_id == selection.instance_id);
        let model = provider.and_then(|provider| {
            let mut models = provider.models.iter();
            models.find(|model| model.slug == selection.model)
        });
        let name = model.zip(provider).map_or_else(
            || selection.model.clone(),
            |(model, provider)| {
                let short = model.short_name.as_deref();
                crate::model_name::trigger_name(&model.name, short, &provider.driver)
            },
        );
        let chosen = chosen_effort(&selection);
        let effort = match model {
            Some(model) => effort_descriptor(model).and_then(|(_, options)| {
                let picked = options.iter().find(|option| match &chosen {
                    Some(chosen) => option.0 == *chosen,
                    None => option.2,
                })?;
                Some((picked.0.clone(), picked.1.clone()))
            }),
            None => chosen.map(|value| (value.clone(), value)),
        };
        Some((selection, name, effort))
    };
    let (from, to) = (side("from")?, side("to")?);
    let model_changed = from.0.model != to.0.model;
    let efforts = from.2.zip(to.2).filter(|(from, to)| from.0 != to.0);
    if !model_changed && efforts.is_none() {
        return None;
    }
    let (from_effort, to_effort) = efforts.unzip();
    let describe = |name: String, effort: Option<(String, String)>| {
        let parts = [model_changed.then_some(name), effort.map(|effort| effort.1)];
        parts.into_iter().flatten().collect::<Vec<_>>().join(" ")
    };
    Some(format!(
        "{} \u{2192} {}",
        describe(from.1, from_effort),
        describe(to.1, to_effort)
    ))
}

/// A radio dot, or a checkbox for a multi-select question.
pub fn radio(selected: bool, multi: bool, theme: &Theme) -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(16.))
        .when_else(multi, |mark| mark.rounded(dp(4.)), Styled::rounded_full)
        .border_1()
        .border_color(if selected {
            theme.primary
        } else {
            theme.foreground.opacity(0.55)
        })
        .when(selected, |radio| radio.bg(theme.primary))
        .children(selected.then(|| {
            if multi {
                icon("check", dp(12.), theme.primary_foreground).into_any_element()
            } else {
                div()
                    .size(dp(6.))
                    .rounded_full()
                    .bg(theme.primary_foreground)
                    .into_any_element()
            }
        }))
}

/// A notice's outline and surface (`variantColors`).
#[derive(Clone, Copy)]
struct Tint {
    edge: gpui_kit::Hsla,
    surface: gpui_kit::Hsla,
}

impl Tint {
    fn none(theme: &Theme) -> Self {
        Self {
            edge: theme.composer_border,
            surface: theme.composer,
        }
    }

    fn of(color: gpui_kit::Hsla, edge: f32, theme: &Theme) -> Self {
        Self {
            edge: color.opacity(edge),
            surface: mix(color, theme.composer, 0.08),
        }
    }
}

/// `ComposerBanner.Attachment`: inset 1.375rem from the card's sides and tucked 17px under its
/// top edge.
fn banner(border: gpui_kit::Hsla, surface: gpui_kit::Hsla) -> gpui_kit::Div {
    div()
        .relative()
        .mx(dp(22.))
        .mb(dp(-17.))
        .px_1()
        .pt(dp(5.))
        .pb(dp(5. + 17.))
        .rounded_t(dp(16.))
        .border_1()
        .border_color(border)
        .bg(surface)
        .text_xs()
        .line_height(dp(16.))
}

/// `ComposerBanner.Row`: a glyph, a title with its description beside it, and an action.
fn notice_row(
    glyph: &'static str,
    title: impl Into<SharedString>,
    description: impl IntoElement,
    action: impl IntoElement,
    theme: &Theme,
) -> gpui_kit::Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .min_h(dp(24.))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .w(dp(24.))
                .child(icon(glyph, dp(12.), theme.muted_foreground)),
        )
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .whitespace_nowrap()
                .line_height(dp(24.))
                .child(
                    div()
                        .flex_none()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(title.into()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(description),
                ),
        )
        .child(action)
}

/// A notice's action. Its outer corner follows the card's.
fn notice_button(
    id: &'static str,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .h(dp(24.))
        .px(dp(7.))
        .rounded(radius())
        .rounded_tr(dp(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(label.into())
}

/// `ComposerBanner.Dismiss`.
fn notice_dismiss(
    id: &'static str,
    label: &'static str,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .size(dp(24.))
        .items_center()
        .justify_center()
        .rounded(radius())
        .rounded_tr(dp(12.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .tip(label)
        .child(icon("x", dp(14.), theme.muted_foreground))
}

fn ghost_icon_button(
    id: &'static str,
    name: &'static str,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(28.))
        .rounded(radius())
        .hover(move |style| style.bg(hover))
        .child(icon(name, dp(16.), theme.muted_foreground))
}

/// `STOP_LANDED_CLICK_GUARD_MS`.
const STOP_CLICK_GUARD: Duration = Duration::from_millis(500);

/// Stop; inert while the stop it already sent lands (`stopPhase` "pending").
fn stop_button(theme: &Theme, size: f32, disabled: bool, cx: &Context<Composer>) -> AnyElement {
    let destructive = theme.destructive;
    div()
        .id("stop")
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(size))
        .rounded_full()
        .bg(destructive.opacity(0.9))
        .when_else(
            disabled,
            |button| button.opacity(0.64),
            |button| {
                button
                    .cursor_pointer()
                    .hover(move |style| style.bg(destructive))
                    .tip(
                        if crate::keybindings::is_bound("thread.stop", "escape", cx) {
                            "Interrupt (Esc)"
                        } else {
                            t("Interrupt")
                        },
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.interrupt(cx)))
            },
        )
        .child(div().size(dp(8.)).rounded(px(1.5)).bg(gpui_kit::white()))
        .into_any_element()
}

fn card_surface(theme: &Theme) -> gpui_kit::Div {
    div()
        .flex()
        .flex_col()
        .rounded(radius_2xl())
        .border_1()
        .border_color(theme.composer_border)
        .bg(theme.composer)
        .shadow(crate::settings::widgets::shadow_xs(theme))
}

thread_local! {
    static HEIGHT: std::cell::Cell<f32> = const { std::cell::Cell::new(0.) };
}

/// The composer's laid-out height, which the terminal drawer leaves to it
/// (`composerReservedHeight`).
pub fn reserved_height() -> f32 {
    HEIGHT.get()
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // gpui-base measures chips while painting and then recounts the auto-grow rows, but a
        // notify during paint draws no new frame, so the box kept the height of the hidden link
        // text. A frame after chips change lays it out at the rows the chips leave.
        if std::mem::take(&mut self.chips_settle) {
            let input = self.input.clone();
            window.on_next_frame(move |_, cx| input.update(cx, |_, cx| cx.notify()));
        }
        let theme = theme(cx).clone();
        let is_draft = matches!(self.session.read(cx).selection, Selection::Draft { .. });
        let keeps_strip = !is_draft && self.shows_strip(cx);
        self.sync_question(window, cx);
        self.typed_answer(cx);
        let question = self.active_question(cx);
        let mut dictation = !self.pending_approval(cx) && self.session.read(cx).is_connected();
        let placeholder = if let Some((request_id, questions, index)) = &question {
            let active = &questions[*index];
            let has_options = !active.options.is_empty();
            let chosen = self
                .drafts
                .get(&active.id)
                .is_some_and(|draft| !draft.selected.is_empty());
            // Typed text doesn't count when the question takes only its options.
            let typed_allowed = active
                .extra
                .get("allowCustomAnswer")
                .and_then(serde_json::Value::as_bool)
                != Some(false);
            dictation &= typed_allowed && !self.session.read(cx).responding.contains(request_id);
            match (has_options, chosen, typed_allowed) {
                (false, _, _) => t(QUESTION_PLACEHOLDER),
                (true, false, _) | (true, true, false) => t(CHOOSE_PLACEHOLDER),
                (true, true, true) => t(CHOSEN_PLACEHOLDER),
            }
        } else if self.pending_approval(cx) {
            t(APPROVAL_PLACEHOLDER)
        } else if self.lacks_provider(cx) {
            t("Enable a provider in Settings to send a message")
        } else {
            t(PLACEHOLDER)
        };
        self.placeholder = placeholder;
        let channel = crate::stage::channel(self.session.read(cx));
        let art = crate::stage::mark(channel, theme.appearance, cx)
            .artwork()
            .map(|art| crate::stage::button(art, 32., theme.appearance, cx));
        let session = self.session.read(cx);
        if session.selection == Selection::None {
            return div().into_any_element();
        }
        let notice = session.notice.clone();
        let running = self.is_running(cx);
        let stopping = session.is_interrupting(cx);
        let locked = session.grants.deny("orchestration:operate");
        let blocked = self.send_block(cx);
        let saving = self.editing.as_ref().is_some_and(|editing| editing.saving);
        let can_send =
            session.can_send() && !session.thread.read(cx).busy && blocked.is_none() && !saving;
        let has_text =
            !self.input.read(cx).value().trim().is_empty() || !self.attached(cx).is_empty();
        let selection = self.effective_model(cx);
        let catalog = selection
            .as_ref()
            .and_then(|selection| Self::catalog(session, selection));
        // A thread names its mode only when it isn't the default one; a draft's strip has its own.
        let (mode, default_mode) = self.runtime_modes(cx);
        let mode_chip = (matches!(session.selection, Selection::Thread(_)) && mode != default_mode)
            .then(|| crate::ui::runtime_mode_label(mode));

        let follow_up = match (running, session.delivery(false, cx)) {
            _ if self.editing.is_some() => t("Update queued message"),
            (false, _) | (_, Delivery::Auto) => t("Submit message"),
            (true, Delivery::Steer) => crate::i18n::once(tr!(
                "Click to steer, {modifier}-click or {shortcut} to queue",
                modifier = MODIFIER,
                shortcut = format!("{MODIFIER}+Enter")
            )),
            (true, Delivery::Queue) if session.delivery(true, cx) == Delivery::Steer => {
                crate::i18n::once(tr!(
                    "Click to queue, {modifier}-click or {shortcut} to steer",
                    modifier = MODIFIER,
                    shortcut = format!("{MODIFIER}+Enter")
                ))
            }
            (true, Delivery::Queue) => t("Queue message"),
        };
        let resume = self.resume_state(cx);
        let compactable = self
            .compactable(cx)
            .filter(|_| resume.is_none() && question.is_none());
        let draft_text = self.input.read(cx).value();
        let follow_up =
            if let Some(tokens) = compactable.filter(|_| self.compacts_before(&draft_text, cx)) {
                let tokens = crate::thread_details::gauges::tokens(tokens);
                crate::i18n::once(tr!(
                    "Summarize {tokens} tokens of history, then send",
                    tokens
                ))
            } else if resume.is_some() {
                t("Resume thread")
            } else {
                follow_up
            };
        let sendable = can_send && (has_text || resume == Some(false));
        let glyph = match session.delivery(window.modifiers().secondary(cx), cx) {
            _ if self.editing.is_some() => "check",
            _ if resume.is_some() => "play-filled",
            Delivery::Auto => "composer-send",
            Delivery::Queue => "list-plus",
            Delivery::Steer => "corner-up-right",
        };
        let shows_stop = running && !has_text && self.editing.is_none();
        if !shows_stop && self.showed_stop {
            self.stop_left = Some(std::time::Instant::now());
        }
        self.showed_stop = shows_stop;
        let primary: AnyElement = if let Some((request_id, questions, index)) = &question {
            let index = *index;
            let last = index + 1 >= questions.len();
            let responding = session.responding.contains(request_id);
            let ready = !responding
                && can_send
                && self.answers_ready(request_id)
                && if last {
                    build_answers(questions, &self.drafts).is_some()
                } else {
                    build_answers(&questions[index..=index], &self.drafts).is_some()
                };
            // `formatPendingPrimaryActionLabel`, compact: the footer is narrower than the 780px
            // wide-actions breakpoint (the chat column is at most 736px).
            let label = if responding {
                t("Submitting...")
            } else if last {
                t("Submit")
            } else {
                t("Next")
            };
            let hover = theme.primary_hover;
            // `disabled:opacity-64` fades the pill as one picture.
            let surface = theme.composer;
            let faded = |color: gpui_kit::Hsla| surface.blend(color.opacity(0.64));
            div()
                .id("submit-answer")
                .flex()
                .flex_none()
                .items_center()
                .h(dp(28.))
                .px_3()
                .rounded_full()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .map(|pill| {
                    if ready {
                        pill.bg(theme.primary)
                            .text_color(theme.primary_foreground)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                    } else {
                        pill.bg(faded(theme.primary))
                            .text_color(faded(theme.primary_foreground))
                    }
                })
                .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
                .child(label)
                .into_any_element()
        } else if shows_stop {
            stop_button(&theme, 32., stopping || locked, cx)
        } else {
            let hover = theme.primary_hover;
            let ink_on_art = art.is_some().then(gpui_kit::white);
            div()
                .id("send")
                .relative()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(dp(32.))
                .rounded_full()
                .map(|button| {
                    // `bg-message-action`, and `disabled:bg-foreground/12`.
                    let (bg, ink) = if sendable {
                        (theme.primary, theme.primary_foreground)
                    } else {
                        (theme.foreground.opacity(0.12), theme.muted_foreground)
                    };
                    let size = if glyph == "composer-send" { 14. } else { 16. };
                    // `disabled:opacity-64` over the art, white on it.
                    button
                        .when(art.is_none(), |button| button.bg(bg))
                        .when(ink_on_art.is_some() && !sendable, |button| {
                            button.opacity(0.64)
                        })
                        .children(art.map(|art| art.absolute().top_0().left_0()))
                        .child(icon(glyph, dp(size), ink_on_art.unwrap_or(ink)))
                })
                .when(sendable, |button| {
                    button
                        .cursor_pointer()
                        .when(ink_on_art.is_none(), |button| {
                            button.hover(move |style| style.bg(hover))
                        })
                })
                .map(|button| match blocked {
                    Some(blocked) => button.tip(blocked),
                    None if !can_send => button,
                    None => button.tip(follow_up),
                })
                .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                    // Clicks meant for Stop must not start the thread again.
                    let left = this.stop_left.map(|left| left.elapsed());
                    if left.is_some_and(|left| left < STOP_CLICK_GUARD) {
                        return;
                    }
                    let other = event.modifiers().secondary(cx) && this.is_running(cx);
                    let intent = if other {
                        Intent::Alternate
                    } else {
                        Intent::Foreground
                    };
                    this.submit_as(intent, window, cx);
                }))
                .into_any_element()
        };
        // A question keeps the stop button beside its submit pill, and Previous before it.
        let stop = (question.is_some() && running)
            .then(|| stop_button(&theme, 28., stopping || locked, cx));
        let previous = question
            .as_ref()
            .is_some_and(|(_, _, index)| *index > 0)
            .then(|| {
                let hover = theme.accent;
                div()
                    .id("previous-question")
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(dp(28.))
                    .mr(dp(6.))
                    .rounded(radius())
                    .border_1()
                    .border_color(theme.input)
                    .bg(crate::settings::widgets::outline_bg(&theme))
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .child(icon("chevron-left", dp(14.), theme.foreground))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let index = this.question_index.saturating_sub(1);
                        this.show_question(index, window, cx);
                    }))
            });

        let hover = theme.accent;
        let (model_name, effort_label, effort_bars) = match catalog {
            Some((provider, model)) => {
                let name = crate::model_name::trigger_name(
                    &model.name,
                    model.short_name.as_deref(),
                    &provider.driver,
                );
                let effort = effort_descriptor(model).and_then(|(_, options)| {
                    let chosen = selection.as_ref().and_then(chosen_effort);
                    options
                        .into_iter()
                        .find(|(id, _, is_default)| {
                            chosen.as_deref().map_or(*is_default, |chosen| chosen == id)
                        })
                        .map(|(_, label, _)| label)
                });
                let bars = crate::prefs::effort_bars()
                    .then(|| effort_glyph(model, selection.as_ref().and_then(chosen_effort)))
                    .flatten();
                (name, effort, bars)
            }
            None => (
                selection
                    .as_ref()
                    .map_or_else(|| "No model".into(), |s| s.model.clone()),
                None,
                None,
            ),
        };
        let (bar_model, bar_effort) = (model_name.clone(), effort_label.clone());
        // Levels off the bar scale keep their word beside the bars.
        let effort_label = effort_label.filter(|_| effort_bars.is_none_or(|bars| bars.named));
        // `resolveRestingComposerControlsLayout`: the permissions chip drops its label first.
        let labels = {
            // Medium weight runs about 2% wider than what is measured.
            let text = |text: &str| f32::from(crate::ui::text_width(text, dp(14.), window)) * 1.02;
            let effort = effort_label.as_ref().map_or(0., |label| 4. + text(label))
                + effort_bars.map_or(0., |bars| 4. + bars.width());
            let model = 40. + text(&model_name).min(224.) + effort;
            let submit = if question.is_some() { 105. } else { 32. };
            let compact = compactable.map_or(0., |_| 110.);
            let row = self.width.min(f32::from(chat_width())) - 18. - compact;
            model
                + 40.
                + mode_chip.map_or(0., |(label, _)| text(label))
                + 8.
                + 28.
                + 8.
                + 36.
                + submit
                <= row
        };
        let no_provider = self
            .lacks_provider(cx)
            .then(|| self.no_provider(&theme, cx));
        let picker_trigger =
            div()
                .id("model-trigger")
                .flex()
                .items_center()
                .gap(dp(6.))
                .h(dp(28.))
                .px_2()
                .rounded(radius())
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground.opacity(0.8))
                .cursor_pointer()
                .when(self.picker_open, |trigger| trigger.bg(hover))
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(|this, _, window, cx| {
                    let open = !this.picker_open;
                    this.set_picker_open(open, window, cx);
                }))
                .children(selection.as_ref().map(|selection| {
                    provider_icon(&selection.instance_id, session, dp(16.), &theme)
                }))
                // Name and effort read as one label ("6 Luna Medium"): a word space apart.
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(div().max_w(dp(224.)).truncate().child(model_name))
                        .children(effort_bars.map(|bars| bars.draw(theme.muted_foreground)))
                        .children(effort_label.map(|effort| {
                            div()
                                .font_weight(FontWeight::NORMAL)
                                .text_color(theme.muted_foreground)
                                .child(effort)
                        })),
                );

        let suggestion = (self.input.read(cx).value().is_empty())
            .then(|| self.offered_suggestion(cx))
            .flatten();
        let card = card_surface(&theme)
            .child(
                // `px-4 pt-4 pb-2` around the editor; the textarea's own inset (4px at its
                // smallest size) is taken out of the horizontal padding.
                // The editor lays its placeholder out on one line; the web's wraps, so it is
                // drawn here, under the empty editor.
                div()
                    .px(dp(12.))
                    .pt_4()
                    .pb_2()
                    .text_sm()
                    .children(self.attachment_strip(&theme, cx))
                    .child(
                        div()
                            .relative()
                            .when(self.input.read(cx).value().is_empty(), |editor| {
                                editor.child(
                                    div()
                                        .absolute()
                                        .top_0()
                                        .left(dp(4.))
                                        .right(dp(4.))
                                        .line_height(body_line())
                                        .text_color(theme.muted_foreground)
                                        .child(match &suggestion {
                                            Some(text) => self.suggestion_hint(text, &theme, cx),
                                            None => self.placeholder.into_any_element(),
                                        }),
                                )
                            })
                            .child(self.editor(cx)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .px_2()
                    .pb_2()
                    .when(question.is_some(), Styled::pt_2)
                    .children(self.attach_button(&theme, cx))
                    .child(div().flex_1())
                    .child(match no_provider {
                        Some(control) => control,
                        None => div()
                            .relative()
                            .min_w_0()
                            .child(picker_trigger)
                            .children(self.picker_open.then(|| {
                                deferred(
                                    div()
                                        .absolute()
                                        .bottom(dp(32.))
                                        .right_0()
                                        .child(self.model_picker(&theme, window, cx)),
                                )
                                .with_priority(1)
                            }))
                            .into_any_element(),
                    })
                    .children(mode_chip.map(|(label, glyph)| {
                        let ink = theme.foreground.opacity(0.8);
                        let open = self.permissions.read(cx).open;
                        div()
                            .relative()
                            .flex_none()
                            .ml(dp(3.))
                            .child(
                                div()
                                    .id("permissions-trigger")
                                    .flex()
                                    .items_center()
                                    .gap(dp(6.))
                                    .h(dp(28.))
                                    .pl(dp(6.))
                                    .pr(dp(9.))
                                    .rounded(radius())
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ink)
                                    .cursor_pointer()
                                    .when(open, |chip| chip.bg(hover))
                                    .hover(move |style| style.bg(hover))
                                    .when(!open, |chip| {
                                        chip.tip(tr!(
                                            "Permissions: {mode}. {description}",
                                            mode = label,
                                            description = crate::permissions::description(mode)
                                        ))
                                    })
                                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                        let hovered = *hovered;
                                        this.permissions
                                            .update(cx, |menu, _| menu.over_trigger = hovered);
                                    }))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let menu = this.permissions.clone();
                                        this.toggle_permissions(&menu, window, cx);
                                    }))
                                    .child(icon(glyph, dp(16.), ink))
                                    .when(labels, |chip| chip.child(label)),
                            )
                            .when(open, |anchor| {
                                anchor.child(
                                    deferred(
                                        div()
                                            .absolute()
                                            .bottom(dp(32.))
                                            .right_0()
                                            .child(self.permissions.clone()),
                                    )
                                    .with_priority(1),
                                )
                            })
                    }))
                    .child(div().w(dp(8.)))
                    .children(previous)
                    .children(compactable.and_then(|tokens| {
                        let named = self.width >= 480.;
                        let toggle = self.compact_toggle(tokens, named, &theme, cx)?;
                        Some(div().flex_none().mr(dp(8.)).child(toggle))
                    }))
                    .child(
                        ghost_icon_button("voice", "mic", &theme)
                            .when(!dictation, |button| button.opacity(0.64)),
                    )
                    .child(div().w(dp(if question.is_some() { 6. } else { 8. })))
                    .child(primary)
                    .children(stop.map(|stop| div().ml(dp(6.)).child(stop))),
            );
        let card = match self.provider_subagent(cx) {
            Some(thread) => {
                let session = self.session.read(cx);
                let parent = session.subagent_parent(thread, cx).map(|parent| {
                    ghost_button(
                        "open-parent",
                        Some("arrow-up-left"),
                        Some(t("Open parent").into()),
                        28.,
                        &theme,
                    )
                    .text_sm()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let parent = parent.clone();
                        this.session
                            .update(cx, |session, cx| session.select_thread(parent, cx));
                    }))
                    .into_any_element()
                });
                let glyph = provider_icon(&thread.provider_instance_id, session, dp(16.), &theme);
                card_surface(&theme).child(bar(
                    glyph,
                    bar_model.into(),
                    bar_effort.map(Into::into),
                    self.bar_status.clone(),
                    parent,
                    self.width.min(f32::from(chat_width())),
                    &theme,
                ))
            }
            None => card,
        };

        let this = cx.entity();
        let badge = self.stash_badge(&theme, cx);
        div()
            .on_key_up(cx.listener(|this, _, _, _| this.key_released()))
            // Ctrl turns the send button into the other action while it is held.
            .when(running && has_text, |composer| {
                composer.on_modifiers_changed(cx.listener(|_, _, _, cx| cx.notify()))
            })
            .relative()
            .flex()
            .w_full()
            .justify_center()
            .px(dp(48.))
            .pb(dp(20.))
            .child(
                gpui_kit::canvas(
                    move |bounds, _, cx| {
                        HEIGHT.set(f32::from(bounds.size.height));
                        // Its own padding is 48px on each side.
                        let width = f32::from(bounds.size.width) - 96.;
                        if this.read(cx).width != width {
                            let this = this.clone();
                            cx.defer(move |cx| {
                                this.update(cx, |this, cx| {
                                    this.width = width;
                                    cx.notify();
                                });
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_w(chat_width())
                    .relative()
                    .child(dock(badge, |dock| {
                        dock.when(!is_draft, |column| {
                            column
                                .child(self.child_approvals.clone())
                                .children(self.notices(false, &theme, cx))
                        })
                        .children(notice.map(|notice| {
                            div()
                                .mb_2()
                                .px_3()
                                .py_2()
                                .rounded(radius())
                                .bg(theme.destructive.opacity(0.12))
                                .text_xs()
                                .text_color(theme.error_foreground)
                                .child(notice)
                        }))
                        .children(question.as_ref().map(
                            |(request, questions, index)| {
                                self.question_banner(request, questions, *index, &theme, cx)
                            },
                        ))
                    }))
                    .child(
                        div()
                            .relative()
                            .children(self.mentions.open().then(|| {
                                let picker = cx.entity().downgrade();
                                let hover = cx.entity().downgrade();
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .right_0()
                                    .child(mentions::drawer(
                                        &self.mentions,
                                        self.menu_icons(&theme, cx),
                                        self.mentions.empty_text(false),
                                        &theme,
                                        &self.mention_list,
                                        move |index, window, cx| {
                                            let _ = picker.update(cx, |this, cx| {
                                                this.pick_mention(index, window, cx);
                                            });
                                        },
                                        move |index, _, cx| {
                                            let _ = hover.update(cx, |this, cx| {
                                                this.mentions.highlight = index;
                                                cx.notify();
                                            });
                                        },
                                    ))
                            }))
                            .children(self.stash_drawer(&theme, window, cx).map(|drawer| {
                                div().absolute().top_0().left_0().right_0().child(drawer)
                            }))
                            .child(card),
                    )
                    .when(keeps_strip, |column| {
                        column.children(self.context_strip.clone())
                    })
                    .when(is_draft, |column| {
                        // Out of flow, so a notice never moves the centred composer.
                        let notices = div()
                            .absolute()
                            .top_full()
                            .left_0()
                            .right_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .pt_4()
                            .children(self.notices(true, &theme, cx));
                        column.children(self.context_strip.clone()).child(notices)
                    }),
            )
            .into_any_element()
    }
}

/// `ComposerBanner.Dock`: the banners, and the stash's badge at their right.
fn dock(
    badge: Option<AnyElement>,
    banners: impl FnOnce(gpui_kit::Div) -> gpui_kit::Div,
) -> gpui_kit::Div {
    let Some(badge) = badge else {
        return banners(div().flex().flex_col());
    };
    let column = banners(div().flex().flex_col().flex_1().min_w_0().mr(dp(-18.)));
    div().flex().items_end().child(column).child(badge)
}

/// The model picker's Favorites tab (`selectedInstanceId === "favorites"` on the web).
const FAVORITES_TAB: &str = "favorites";

fn rail_indicator(theme: &Theme) -> gpui_kit::Div {
    div()
        .absolute()
        .right_0()
        .top(dp(8.))
        .w(dp(3.))
        .h(dp(20.))
        .rounded_full()
        .bg(theme.primary)
}
