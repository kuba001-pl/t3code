//! What the open thread came from and what it started (`ThreadRelationshipsControl.tsx`): its
//! parent and forks, its agents, and its side chats.

use std::collections::HashMap;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription,
    Task, div,
};
use serde_json::{Value, json};
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::{RunStatus, ThreadId};
use t3_client::t3_protocol::serde_util::Extra;
use t3_client::t3_protocol::shell::{Lineage, ServerKey, ThreadShell};
use t3_client::t3_protocol::thread::Run;

use super::items::Visibility;
use super::rows::{self, action, heading};
use super::{Menu, Request, ThreadDetails};
use crate::i18n::t;
use crate::menu;
use crate::prefs::dp;
use crate::session::{Selection, request};
use crate::settings::widgets::nested_scroll;
use crate::subagents::lineage::{mark, section_status, title, trailing};
use crate::subagents::logic::{self, normalize};
use crate::subagents::{Intent, OpenSubagent, Subagents};
use crate::theme::Theme;
use crate::ui::{Sign, Tipped, icon};

/// `THREAD_LINEAGE_INITIAL_COUNT` and `THREAD_LINEAGE_PAGE_COUNT`.
const FIRST: usize = 6;
const PAGE: usize = 12;

/// What the block keeps while it shows one thread.
pub(super) struct Relations {
    agents: Entity<Subagents>,
    /// Rows shown per list, by its name.
    shown: HashMap<&'static str, usize>,
    scrolls: HashMap<&'static str, ScrollHandle>,
    previous_open: bool,
    /// Titles of related threads the shell leaves out; `None` for one that is gone.
    titles: HashMap<ThreadId, Option<String>>,
    asked: Option<Task<()>>,
    working: Option<&'static str>,
    _events: [Subscription; 2],
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Parent,
    Fork,
    SideChat,
    Transfer,
}

struct Relation {
    thread: ThreadId,
    kind: Kind,
    status: String,
    created: String,
    agent: bool,
}

/// The thread another one continues: where it was forked, else its parent.
fn origin(lineage: &Lineage, extra: &Extra) -> Option<ThreadId> {
    let fork = extra.get("forkedFrom").filter(|from| from["type"] == "run");
    fork.and_then(|from| from["threadId"].as_str())
        .map(ThreadId::from)
        .or_else(|| lineage.parent_thread_id.clone())
}

fn status_of(shell: &ThreadShell) -> String {
    let live = shell.activity_run_status.clone().flatten();
    live.unwrap_or_else(|| logic::run_status(shell))
}

/// `threadRelationshipStatusLabel`.
fn label(status: &str) -> &'static str {
    match status {
        "" => crate::i18n::meaning(0x0591_b689_3eeb_a4d0, "Unknown"),
        "preparing" | "starting" => crate::i18n::meaning(0x46a1_f59b_084a_6fbe, "Starting"),
        "rolled_back" => t("Reverted"),
        "resolved_native" => t("Resolved (native)"),
        "resolved_portable" => t("Resolved (portable)"),
        "consumed" => t("Consumed"),
        "superseded" => t("Superseded"),
        status => logic::status_label(normalize(status)),
    }
}

/// `immediateThreadRelationships` without the subagents, ordered like the web: the parent, then
/// the newest first.
fn relations<'a>(
    thread: &ThreadId,
    detail: Option<&ThreadDetail>,
    shells: impl Iterator<Item = &'a ThreadShell>,
    lookup: impl Fn(&ThreadId) -> Option<&'a ThreadShell>,
) -> Vec<Relation> {
    let own = match (detail, lookup(thread)) {
        (Some(detail), _) => Some((&detail.thread.lineage, &detail.thread.extra)),
        (None, shell) => shell.map(|shell| (&shell.lineage, &shell.extra)),
    };
    let mut found = Vec::new();
    let relation = |id: ThreadId, kind: Kind, status: Option<String>, agent: bool| {
        let shell = lookup(&id);
        Relation {
            kind,
            status: status.or_else(|| shell.map(status_of)).unwrap_or_default(),
            created: shell
                .map(|shell| shell.created_at.clone())
                .unwrap_or_default(),
            thread: id,
            agent,
        }
    };
    if let Some((lineage, extra)) = own
        && let Some(parent) = origin(lineage, extra)
    {
        let agent = lineage.relationship_to_parent.as_deref() == Some("subagent");
        found.push(relation(parent, Kind::Parent, None, agent));
    }
    for shell in shells {
        let subagent = shell.lineage.relationship_to_parent.as_deref() == Some("subagent");
        if shell.id == *thread
            || (subagent && !shell.is_side_chat())
            || origin(&shell.lineage, &shell.extra).as_ref() != Some(thread)
        {
            continue;
        }
        let kind = if shell.is_side_chat() {
            Kind::SideChat
        } else {
            Kind::Fork
        };
        found.push(relation(shell.id.clone(), kind, None, false));
    }
    let started = |id: &ThreadId| {
        let agents = detail.into_iter().flat_map(|detail| &detail.subagents);
        agents
            .into_iter()
            .any(|agent| agent["childThreadId"] == id.as_str())
    };
    for transfer in detail
        .into_iter()
        .flat_map(|detail| &detail.context_transfers)
    {
        let ends = ["sourceThreadId", "targetThreadId"]
            .map(|end| transfer[end].as_str().map(ThreadId::from));
        let [Some(from), Some(to)] = ends else {
            continue;
        };
        let other = if from == *thread { to } else { from };
        if other != *thread && !found.iter().any(|held| held.thread == other) && !started(&other) {
            let status = transfer["status"].as_str().map(str::to_owned);
            found.push(relation(other, Kind::Transfer, status, false));
        }
    }
    found.sort_by(|a, b| {
        ((a.kind != Kind::Parent).cmp(&(b.kind != Kind::Parent)))
            .then_with(|| b.created.cmp(&a.created))
            .then_with(|| a.thread.cmp(&b.thread))
    });
    found
}

/// `resolveLatestMergeBackRun`.
fn merge_run(runs: &[Run]) -> Option<&Run> {
    let done = |run: &&Run| matches!(run.status, RunStatus::Waiting | RunStatus::Completed);
    let latest = runs.iter().filter(done).max_by_key(|run| run.ordinal)?;
    let busy = runs.iter().any(|run| {
        run.ordinal > latest.ordinal
            && matches!(
                run.status,
                RunStatus::Preparing | RunStatus::Starting | RunStatus::Running
            )
    });
    (!busy).then_some(latest)
}

/// `canDetachThreadProviderSession`.
fn can_detach(detail: &ThreadDetail) -> bool {
    let live = |session: &&Value| session["status"] != "stopped" && session["status"] != "error";
    let active = (detail.runs.iter().rev())
        .find(|run| run.status.is_active())
        .and_then(|run| run.extra.get("providerThreadId")?.as_str())
        .or(detail.thread.active_provider_thread_id.as_deref());
    let threads = &detail.provider_threads;
    let attached = threads
        .iter()
        .find(|thread| active.is_some() && thread["id"].as_str() == active)
        .or_else(|| {
            threads.iter().find(|thread| {
                thread["appThreadId"] == detail.thread.id.as_str()
                    && !thread["providerSessionId"].is_null()
            })
        });
    match attached.and_then(|thread| thread["providerSessionId"].as_str()) {
        Some(id) => (detail.provider_sessions.iter())
            .find(|session| session["id"] == id)
            .is_some_and(|session| live(&session)),
        None => detail
            .provider_sessions
            .iter()
            .any(|session| live(&session)),
    }
}

impl ThreadDetails {
    fn follow_relations(&mut self, thread: &ThreadId, cx: &mut Context<Self>) {
        let held = self.relations.as_ref();
        if held.is_some_and(|held| held.agents.read(cx).thread == *thread) {
            return;
        }
        let session = self.session.clone();
        let agents = cx.new(|cx| Subagents::new(session, thread.clone(), cx));
        let events = [
            cx.observe(&agents, |_, _, cx| cx.notify()),
            cx.subscribe(&agents, |_, _, event: &OpenSubagent, cx| {
                cx.emit(Request::OpenThread(event.thread.clone(), event.intent));
            }),
        ];
        self.relations = Some(Relations {
            agents,
            shown: HashMap::new(),
            scrolls: HashMap::new(),
            previous_open: false,
            titles: HashMap::new(),
            asked: None,
            working: None,
            _events: events,
        });
    }

    /// Asks once for the titles the shell does not have (archived and deleted threads).
    fn ask_titles(&mut self, missing: Vec<ThreadId>, cx: &mut Context<Self>) {
        let Some(held) = &self.relations else { return };
        if missing.is_empty() || held.asked.is_some() {
            return;
        }
        let session = self.session.read(cx);
        let answer = session.call_on(
            session.key,
            "orchestration.getThreadTitles",
            json!({ "threadIds": missing }),
        );
        let task = cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                let Some(held) = &mut this.relations else {
                    return;
                };
                held.asked = None;
                let Ok(titles) = answer else { return };
                held.titles.extend(missing.into_iter().map(|id| {
                    let title = titles[id.as_str()].as_str().map(str::to_owned);
                    (id, title)
                }));
                cx.notify();
            });
        });
        if let Some(held) = &mut self.relations {
            held.asked = Some(task);
        }
    }

    pub(super) fn relationships(
        &mut self,
        visible: &Visibility,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let session = self.session.read(cx);
        let Selection::Thread(thread) = session.selection.clone() else {
            return None;
        };
        let model = session.thread.read(cx);
        let detail = model
            .detail
            .as_ref()
            .filter(|detail| detail.thread.id == thread);
        let threads = &session.shell.threads;
        let found = relations(&thread, detail, threads.values(), |id| threads.get(id));
        let missing: Vec<ThreadId> = (found.iter())
            .filter(|relation| !threads.contains_key(&relation.thread))
            .map(|relation| relation.thread.clone())
            .collect();
        let fork = detail.filter(|detail| {
            detail.thread.lineage.relationship_to_parent.as_deref() == Some("fork")
        });
        let merge = fork.map(|detail| merge_run(&detail.runs).map(|run| run.id.clone()));
        let detach = detail.is_some_and(can_detach);
        let delegated = detail.and_then(|detail| detail.thread.extra.get("delegatedFrom"));
        let delegated = delegated.filter(|from| from.is_object()).cloned();
        let from_label = detail
            .and_then(|detail| detail.thread.extra.get("linkOrigin"))
            .and_then(|origin| origin["label"].as_str())
            .map(str::to_owned);

        self.follow_relations(&thread, cx);
        let held = self.relations.as_ref()?;
        let named = |id: &ThreadId| {
            let shell = self.session.read(cx).shell.threads.get(id);
            shell
                .map(|shell| shell.title.clone())
                .or_else(|| held.titles.get(id).cloned().flatten())
        };
        let known: Vec<(Relation, String)> = found
            .into_iter()
            .filter_map(|relation| named(&relation.thread).map(|title| (relation, title)))
            .collect();
        let unasked = missing
            .into_iter()
            .filter(|id| !held.titles.contains_key(id))
            .collect();
        let (side_chats, related): (Vec<_>, Vec<_>) = known
            .into_iter()
            .partition(|(relation, _)| relation.kind == Kind::SideChat);
        let agents = held.agents.clone();
        self.ask_titles(unasked, cx);

        let (active, previous) = {
            let shell = &self.session.read(cx).shell;
            let agents = agents.read(cx);
            (agents.direct(false, shell), agents.direct(true, shell))
        };
        let subagents = !active.is_empty() || !previous.is_empty();
        let lineage = visible.has("lineage")
            && (subagents
                || !related.is_empty()
                || delegated.is_some()
                || (detach && !side_chats.is_empty()));
        let chats = visible.has("sideChats") && !side_chats.is_empty();
        if !lineage && !chats {
            return None;
        }

        let mut block = div();
        if lineage {
            let running = active.iter().filter(|row| row.status == "running").count();
            // A lone "Previous agents" row still carries the button that opens the panel.
            let actions = self.lineage_actions(subagents, detach, theme, cx);
            let name = match running {
                0 => crate::i18n::meaning(0x205a_ebd3_9280_171b, "Lineage").to_owned(),
                running => tr!("Lineage · {runningCount} running", runningCount = running),
            };
            block = block.child(heading(name, actions, theme));
            block = block
                .children(delegated.map(|from| self.delegated_row(&from, from_label, theme, cx)));
            let rows: Vec<AnyElement> = related
                .iter()
                .enumerate()
                .map(|(index, (relation, title))| {
                    let merge = merge.as_ref().filter(|_| relation.kind == Kind::Parent);
                    self.relation_row(
                        ("lineage-related", index),
                        relation,
                        title,
                        merge,
                        theme,
                        cx,
                    )
                })
                .collect();
            block = block.children(self.lineage_list("related", rows, theme, cx));
            let rows = agents.update(cx, |agents, cx| {
                agents.keep_time(cx);
                let row = |row| agents.lineage_row(row, theme, cx);
                active.iter().map(row).collect::<Vec<_>>()
            });
            block = block.children(self.lineage_list("active", rows, theme, cx));
            if !previous.is_empty() {
                let open = self
                    .relations
                    .as_ref()
                    .is_some_and(|held| held.previous_open);
                let failed = previous.iter().filter(|row| row.status == "failed").count();
                let ink = theme.muted_foreground;
                let toggle = rows::row("lineage-previous", theme)
                    .child(icon("bot", dp(16.), ink))
                    .child(rows::label(t("Previous agents")))
                    .children(
                        (failed > 0).then(|| section_status(tr!("{failed} failed", failed), theme)),
                    )
                    .when(!open, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::NORMAL)
                                .text_color(ink)
                                .child(previous.len().to_string()),
                        )
                    })
                    .child(icon(
                        if open {
                            "chevron-down"
                        } else {
                            "chevron-right"
                        },
                        dp(16.),
                        ink,
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(held) = &mut this.relations {
                            held.previous_open = !held.previous_open;
                            cx.notify();
                        }
                    }));
                block = block.child(toggle);
                if open {
                    let rows = agents.update(cx, |agents, cx| {
                        let row = |row| agents.lineage_row(row, theme, cx);
                        previous.iter().map(row).collect::<Vec<_>>()
                    });
                    block = block.children(self.lineage_list("previous", rows, theme, cx));
                }
            }
        }
        if chats {
            let running = side_chats
                .iter()
                .filter(|(relation, _)| normalize(&relation.status) == "running")
                .count();
            let name = match running {
                0 => t("Side chats").to_owned(),
                running => tr!(
                    "Side chats · {runningSideChats} running",
                    runningSideChats = running
                ),
            };
            let rows: Vec<AnyElement> = side_chats
                .iter()
                .enumerate()
                .map(|(index, (relation, title))| {
                    self.relation_row(("lineage-side", index), relation, title, None, theme, cx)
                })
                .collect();
            let section = div()
                .when(lineage, |section| {
                    section
                        .mt(dp(10.))
                        .mx(dp(-8.))
                        .px_2()
                        .pt_2()
                        .border_t_1()
                        .border_color(theme.border.opacity(0.65))
                })
                .child(heading(name, None, theme))
                .children(self.lineage_list("side", rows, theme, cx));
            block = block.child(section);
        }
        Some(block.into_any_element())
    }

    /// `ThreadLineageRowList`: the first rows of a list, and a button for the next page.
    fn lineage_list(
        &mut self,
        name: &'static str,
        mut rows: Vec<AnyElement>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let held = self.relations.as_mut().filter(|_| !rows.is_empty())?;
        let shown = held.shown.get(name).copied().unwrap_or(FIRST);
        let hidden = rows.len().saturating_sub(shown);
        rows.truncate(shown);
        let scroll = held.scrolls.entry(name).or_default();
        let list = nested_scroll(
            div()
                .id(name)
                .flex()
                .flex_col()
                .max_h(dp(216.))
                .children(rows.into_iter().map(|row| div().flex_none().child(row))),
            scroll,
        );
        let ink = theme.muted_foreground.opacity(0.7);
        let more = (hidden > 0).then(|| {
            rows::row(SharedString::from(format!("lineage-more-{name}")), theme)
                .text_sm()
                .text_color(ink)
                .child(icon("plus", dp(16.), ink))
                .child(tr!("Show {} more", _ = hidden.min(PAGE)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(held) = &mut this.relations {
                        held.shown.insert(name, shown + PAGE);
                        cx.notify();
                    }
                }))
        });
        Some(div().child(list).children(more).into_any_element())
    }

    fn lineage_actions(
        &self,
        subagents: bool,
        detach: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let ink = theme.foreground.opacity(0.8);
        let panel = subagents.then(|| {
            action(
                "lineage-panel",
                icon("panel-right", dp(14.), ink),
                true,
                theme,
            )
            .tip_left(4., t("Open subagents in panel"), Vec::new())
            .on_click(cx.listener(|_, _, _, cx| cx.emit(Request::Subagents)))
        });
        let idle = self
            .relations
            .as_ref()
            .is_some_and(|held| held.working.is_none());
        let open = self.menu == Some(Menu::Lineage);
        let more = detach.then(|| {
            let button = action("lineage-more", icon("ellipsis", dp(14.), ink), idle, theme)
                .on_hover(cx.listener(|this, hovered: &bool, _, _| this.over_trigger = *hovered))
                .when(idle, |button| {
                    button.on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_menu(Menu::Lineage, window, cx);
                    }))
                });
            div().relative().child(button).when(open, |anchor| {
                let detach = menu::row("lineage-detach", theme)
                    .child(icon("unplug", dp(14.), theme.muted_foreground))
                    .child(menu::Name(t("Disconnect agent session").into()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_menu(cx);
                        this.detach(cx);
                    }));
                anchor.child(
                    gpui_kit::deferred(
                        div().absolute().top(dp(28.)).right_0().child(
                            menu::surface(theme)
                                .id("lineage-menu")
                                .w(dp(240.))
                                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                    if !this.over_trigger {
                                        this.close_menu(cx);
                                    }
                                }))
                                .on_escape(cx.listener(|this, (), _, cx| this.close_menu(cx)))
                                .child(detach),
                        ),
                    )
                    .with_priority(2),
                )
            })
        });
        (panel.is_some() || more.is_some()).then(|| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(dp(2.))
                .children(panel)
                .children(more)
                .into_any_element()
        })
    }

    fn relation_row(
        &self,
        id: (&'static str, usize),
        relation: &Relation,
        name: &str,
        merge: Option<&Option<String>>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ink = theme.muted_foreground;
        let (glyph, hint) = match relation.kind {
            Kind::Parent if relation.agent => {
                ("corner-left-up", t("Open parent agent in this chat"))
            }
            Kind::Parent => ("corner-left-up", t("Open parent thread in this chat")),
            Kind::Fork => ("git-fork", t("Open fork in this chat")),
            Kind::SideChat => ("messages-square", t("Open side chat")),
            Kind::Transfer => ("git-fork", t("Open context transfer in this chat")),
        };
        let status = normalize(&relation.status);
        let glyph = icon(glyph, dp(16.), ink).into_any_element();
        let above = Sign::any(self.session.read(cx));
        let group: SharedString = format!("{}-{}", id.0, id.1).into();
        let arrow = div()
            .flex_none()
            .opacity(0.)
            .group_hover(group.clone(), |style| style.opacity(1.))
            .child(icon("arrow-right", dp(12.), ink));
        let ending = trailing(label(&relation.status), status == "failed", theme);
        let side = relation.kind == Kind::SideChat;
        let thread = relation.thread.clone();
        let open = cx.listener(move |_, event: &ClickEvent, _, cx| {
            let intent = match (side, event.modifiers().secondary(cx)) {
                (false, _) => Intent::Main,
                (true, false) => Intent::Primary,
                (true, true) => Intent::Alternate,
            };
            cx.emit(Request::OpenThread(thread.clone(), intent));
        });
        let body = |row: gpui_kit::Stateful<gpui_kit::Div>| {
            row.child(mark(glyph, above, status, theme))
                .child(title(name.to_owned(), theme))
                .child(arrow)
                .tip_left(16., name.to_owned(), vec![hint.to_owned()])
                .on_click(open)
        };
        let Some(run) = merge else {
            return body(rows::row(id, theme).group(group))
                .child(ending)
                .into_any_element();
        };
        let working = self.relations.as_ref().and_then(|held| held.working);
        let enabled = run.is_some() && working.is_none();
        let hint = if run.is_none() {
            t("Complete a run in this fork before merging it back").to_owned()
        } else {
            tr!(
                "Merge this conversation back into {parentTitle}",
                parentTitle = name
            )
        };
        let target = relation.thread.clone();
        let run = run.clone();
        let glyph = if working == Some("merge") {
            "loader-circle"
        } else {
            "git-merge"
        };
        let button = div()
            .id("lineage-merge")
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w(dp(32.))
            .h(dp(32.))
            .map(|button| {
                if enabled {
                    let fill = rows::hover_fill(theme);
                    button
                        .cursor_pointer()
                        .hover(move |style| style.bg(fill))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.merge_back(target.clone(), run.clone(), cx);
                        }))
                } else {
                    button.opacity(0.64)
                }
            })
            .child(icon(glyph, dp(12.), theme.foreground.opacity(0.8)))
            .tip_left(4., hint, Vec::new());
        rows::split(body(rows::primary(id, theme)), false, theme)
            .group(group)
            .child(button)
            .child(ending.pl_1().pr(dp(11.)))
            .into_any_element()
    }

    /// `DelegatedFromRow`: the thread on another machine whose agent asked for this one.
    fn delegated_row(
        &self,
        from: &Value,
        fallback: Option<String>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let session = self.session.read(cx);
        let id = ThreadId::from(from["threadId"].as_str().unwrap_or_default());
        let machine = (session.machines.iter())
            .find(|machine| machine.saved.id.as_deref() == from["environmentId"].as_str());
        let name = (session.shell.threads.get(&id))
            .map(|thread| thread.title.clone())
            .or_else(|| from["title"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let known = machine.map(|machine| machine.environment_label().to_owned());
        let label = known.clone().or(fallback);
        let hint = match (&known, &label) {
            (Some(label), _) => tr!("Open parent agent on {label}", label),
            (None, Some(label)) => {
                tr!(
                    "Delegated from {label}. Connect to it to open the parent thread.",
                    label
                )
            }
            _ => t("Delegated from a linked environment. Connect to it to open the parent thread.")
                .to_owned(),
        };
        let glyph = icon("corner-left-up", dp(16.), theme.muted_foreground);
        let server = machine.map(|machine| machine.key);
        let row = rows::row("lineage-delegated", theme)
            .child(mark(
                glyph.into_any_element(),
                Sign::any(session),
                "idle",
                theme,
            ))
            .child(title(name.clone(), theme))
            .children(label.map(|label| {
                trailing(tr!("on {}", _ = label), false, theme)
                    .max_w(gpui_kit::relative(0.5))
                    .truncate()
            }))
            .tip_left(16., name, vec![hint]);
        let Some(server) = server else {
            return row.opacity(0.64).cursor_default().into_any_element();
        };
        row.on_click(cx.listener(move |this, _, _, cx| {
            this.open_delegator(server, id.clone(), cx);
        }))
        .into_any_element()
    }

    /// The parent may be gone since: its machine says whether it still has it.
    fn open_delegator(&mut self, server: ServerKey, thread: ThreadId, cx: &mut Context<Self>) {
        if self.busy_row.is_some() {
            return;
        }
        let answer = self.session.read(cx).call_on(
            server,
            "orchestration.getThreadTitles",
            json!({ "threadIds": [thread] }),
        );
        let shown = self.shown_for.clone();
        let task = cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.busy_row = None;
                if this.shown_for != shown {
                    return;
                }
                use crate::toast::{Kind, Toast};
                match answer {
                    Err(_) => crate::toast::show(
                        Toast::new(Kind::Error, t("Could not open the parent thread")),
                        cx,
                    ),
                    Ok(titles) if titles[thread.as_str()].is_null() => crate::toast::show(
                        Toast::new(Kind::Info, t("The parent thread was deleted")),
                        cx,
                    ),
                    Ok(_) => cx.emit(Request::OpenThread(thread, Intent::Main)),
                }
            });
        });
        self.busy_row = Some(("delegated".into(), task));
    }

    /// Runs one command of the block; `done` follows a success.
    fn relate(
        &mut self,
        working: &'static str,
        commands: Vec<Value>,
        failed: &'static str,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let Some(held) = self
            .relations
            .as_mut()
            .filter(|held| held.working.is_none())
        else {
            return;
        };
        held.working = Some(working);
        cx.notify();
        let mut rest = commands.into_iter();
        let Some(mut command) = rest.next() else {
            held.working = None;
            return;
        };
        command["commandId"] = crate::issues::uuid_v4().into();
        let rest: Vec<Value> = rest.collect();
        let method = "orchestration.dispatchCommand";
        request(
            &self.session,
            method,
            command,
            cx,
            move |this: &mut Self, result, cx| {
                if let Some(held) = &mut this.relations {
                    held.working = None;
                }
                cx.notify();
                if result.is_err() {
                    crate::toast::show(
                        crate::toast::Toast::new(crate::toast::Kind::Error, failed),
                        cx,
                    );
                } else if rest.is_empty() {
                    done(this, cx);
                } else {
                    this.relate(working, rest, failed, cx, done);
                }
            },
        );
    }

    fn merge_back(&mut self, target: ThreadId, run: Option<String>, cx: &mut Context<Self>) {
        let (Some(source), Some(run)) = (self.open_thread(cx), run) else {
            return;
        };
        let command = json!({
            "type": "thread.merge_back",
            "createdBy": "user",
            "creationSource": "web",
            "sourceThreadId": source,
            "targetThreadId": target,
            "sourcePoint": { "type": "run", "runId": run },
        });
        self.relate(
            "merge",
            vec![command],
            t("Could not merge back"),
            cx,
            |_, cx| {
                cx.emit(Request::OpenThread(target, Intent::Main));
            },
        );
    }

    /// `stopThreadSession`: detaches every provider session of the thread.
    fn detach(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.open_thread(cx) else {
            return;
        };
        let model = self.session.read(cx).thread.read(cx);
        let sessions = model
            .detail
            .iter()
            .flat_map(|detail| &detail.provider_sessions);
        let commands = sessions
            .map(|session| {
                json!({
                    "type": "provider-session.detach",
                    "threadId": thread,
                    "providerSessionId": session["id"],
                    "reason": "client-requested",
                })
            })
            .collect();
        let failed = t("Could not disconnect agent session");
        self.relate("detach", commands, failed, cx, |_, _| {});
    }

    fn open_thread(&self, cx: &App) -> Option<ThreadId> {
        match &self.session.read(cx).selection {
            Selection::Thread(id) => Some(id.clone()),
            _ => None,
        }
    }
}
