//! What can be done to a thread from the command palette and the sidebar row's menu
//! (`threadActionMenu.logic.ts`, `buildSidebarThreadMenuItems`).

use gpui_kit::{App, Context, Entity, SharedString};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::{ThreadShell, ThreadStatus};

use crate::context_menu::Item;
use crate::session::{RequestThreadExit, Session, ThreadExit};
use crate::thread_list::Group;

#[derive(Clone)]
pub enum ThreadAct {
    CopyReference,
    NewOnBranch,
    Pin(bool),
    Settle,
    Unsettle,
    Wake,
    Snooze(String),
    CustomSnooze,
    ShareWithGuest,
    Group,
    JoinGroup(Group),
    Ungroup,
    MoveToProject,
    TurnIntoProject,
    ContinueElsewhere,
    RegenerateTitle,
    MarkUnread,
    AutoSettle(bool),
    Copy(String),
    Archive,
    Delete,
    RestartSession,
}

fn exit(session: &Entity<Session>, exit: ThreadExit, thread_id: ThreadId, cx: &mut App) {
    session.update(cx, |_, cx| cx.emit(RequestThreadExit::one(exit, thread_id)));
}

/// Runs an action on a thread (`useThreadActionMenu`'s `run`); whether the composer takes the
/// focus after it, or `None` when a dialog opens instead.
pub fn run(
    session: &Entity<Session>,
    thread_id: ThreadId,
    act: ThreadAct,
    cx: &mut App,
) -> Option<bool> {
    let (title, environment) = {
        let session = session.read(cx);
        let thread = session.shell.threads.get(&thread_id)?;
        (thread.title.clone(), session.environment_id.clone())
    };
    let command = |kind: &'static str, fields: Value, failure: &'static str| {
        let thread_id = thread_id.clone();
        move |session: &mut Session, cx: &mut Context<Session>| {
            session.thread_command(kind, &thread_id, fields, cx, move |_, error, cx| {
                if let Some(error) = error {
                    crate::toast::show(
                        crate::toast::Toast::new(crate::toast::Kind::Error, failure)
                            .description(error),
                        cx,
                    );
                }
            });
        }
    };
    match act {
        ThreadAct::CopyReference => {
            let link = format!(
                "https://app.t3.codes/threads/{}/{}",
                environment.unwrap_or_default(),
                thread_id
            );
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(link));
            crate::toast::show(
                crate::toast::Toast::new(crate::toast::Kind::Success, "Thread copied")
                    .description(title),
                cx,
            );
        }
        ThreadAct::Copy(text) => {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
        }
        ThreadAct::NewOnBranch => {
            session.update(cx, |session, cx| {
                session.start_draft_on_branch(&thread_id, cx);
            });
            return Some(true);
        }
        ThreadAct::Pin(true) => session.update(cx, |session, cx| session.pin(thread_id, cx)),
        ThreadAct::Pin(false) => exit(session, ThreadExit::Unpin, thread_id, cx),
        ThreadAct::Settle => session.update(cx, |session, cx| session.settle(thread_id, cx)),
        ThreadAct::Unsettle => {
            session.update(cx, |session, cx| session.unsettle(thread_id, cx));
        }
        ThreadAct::Wake => session.update(cx, |session, cx| session.unsnooze(thread_id, cx)),
        ThreadAct::Snooze(until) => {
            session.update(cx, |session, cx| session.snooze(thread_id, until, cx));
        }
        ThreadAct::RegenerateTitle => session.update(
            cx,
            command(
                "thread.metadata.update",
                json!({"regenerateTitle": true}),
                "Failed to regenerate title",
            ),
        ),
        ThreadAct::MarkUnread => session.update(
            cx,
            command("thread.mark-unread", json!({}), "Failed to mark unread"),
        ),
        ThreadAct::AutoSettle(enabled) => session.update(
            cx,
            command(
                "thread.auto-settle.set",
                json!({"enabled": enabled}),
                "Failed to update auto-settle",
            ),
        ),
        ThreadAct::Archive => exit(session, ThreadExit::Archive, thread_id, cx),
        ThreadAct::Delete => {
            exit(session, ThreadExit::Delete, thread_id, cx);
            return None;
        }
        // The workspace closes the palette and opens the dialog.
        ThreadAct::CustomSnooze => {
            session.update(cx, |_, cx| {
                cx.emit(crate::session::RequestCustomSnooze(vec![thread_id]));
            });
            return None;
        }
        ThreadAct::ShareWithGuest => {
            session.update(cx, |_, cx| {
                cx.emit(crate::session::RequestGuestShare(thread_id));
            });
            return None;
        }
        ThreadAct::Group => {
            session.update(cx, |_, cx| {
                cx.emit(crate::session::RequestThreadGroup(
                    crate::thread_groups::Request::Add(thread_id),
                ));
            });
            return None;
        }
        ThreadAct::JoinGroup(group) => session.update(cx, |session, cx| {
            session.set_group(vec![thread_id], Some(group), cx);
        }),
        ThreadAct::Ungroup => session.update(cx, |session, cx| {
            session.set_group(vec![thread_id], None, cx);
        }),
        ThreadAct::MoveToProject => {
            session.update(cx, |_, cx| {
                cx.emit(crate::session::RequestThreadMove(thread_id));
            });
            return None;
        }
        ThreadAct::TurnIntoProject => session.update(cx, |session, cx| {
            crate::thread_move::turn_into_project(session, &thread_id, cx);
        }),
        ThreadAct::ContinueElsewhere => {
            session.update(cx, |_, cx| {
                cx.emit(crate::session::RequestThreadHandoff(thread_id));
            });
            return None;
        }
        ThreadAct::RestartSession => {
            session.update(cx, |session, cx| {
                session.restart_agent_session(thread_id, cx);
            });
        }
    }
    Some(false)
}

/// A run is under way (`!threadRuntimeCanArchive`): archive and moves wait for it.
pub fn busy(thread: &ThreadShell) -> bool {
    matches!(
        thread.status,
        ThreadStatus::Preparing | ThreadStatus::Starting | ThreadStatus::Running
    )
}

/// What a row of the sidebar menu does.
pub enum Entry {
    Act(ThreadAct),
    Rename,
}

/// The snooze presets as menu items, then "Custom…"; `act` records what each id does.
pub fn snooze_items(
    session: &Session,
    mut act: impl FnMut(SharedString, ThreadSnooze),
) -> Vec<Item> {
    let presets = crate::snooze::presets(session.snooze_presets.as_ref(), crate::time::now_ms());
    let mut items: Vec<Item> = presets
        .into_iter()
        .enumerate()
        .map(|(index, preset)| {
            let id = SharedString::from(format!("snooze:{index}"));
            act(id.clone(), ThreadSnooze::Until(preset.until));
            Item::new(id, preset.label).detail((!preset.when.is_empty()).then_some(preset.when))
        })
        .collect();
    act("snooze:custom".into(), ThreadSnooze::Custom);
    let custom = Item::new("snooze:custom", "Custom…");
    items.push(if items.is_empty() {
        custom
    } else {
        custom.separated()
    });
    items
}

pub enum ThreadSnooze {
    Until(String),
    Custom,
}

/// `submenuOrSingle`: a submenu, or its only entry shown directly.
fn submenu_or_single(
    id: &'static str,
    label: &'static str,
    mut children: Vec<Item>,
) -> Option<Item> {
    if children.len() <= 1 {
        return children.pop();
    }
    Some(Item::new(id, label).submenu(children))
}

/// The sidebar row menu and what each of its ids does: status, edit and organize, transfer and
/// copy, remove.
pub fn sidebar_items(
    session: &Session,
    thread: &ThreadShell,
    cx: &mut App,
) -> (Vec<Item>, Vec<(SharedString, Entry)>) {
    let mut entries: Vec<(SharedString, Entry)> = Vec::new();
    let mut snoozes = Vec::new();
    let mut act = |id: &'static str, entry: Entry| {
        entries.push((id.into(), entry));
        id
    };
    // The keys act on the open thread, so only its row names them.
    let open = session.selection == crate::session::Selection::Thread(thread.id.clone())
        && session.page == crate::session::Page::Chat;
    let shortcut = |command: &str, default: &'static str| {
        open.then(|| crate::keybindings::shortcut(command, default, cx))
            .flatten()
            .filter(|spec| !spec.is_empty())
            .map(|spec| crate::keybindings::label(&spec))
    };
    let busy = busy(thread);
    let pin = shortcut("thread.pin", "mod+shift+p");
    let settle = shortcut("thread.settle", "mod+shift+s");
    let mut items = vec![if crate::thread_list::is_pinned(thread) {
        Item::new(act("unpin", Entry::Act(ThreadAct::Pin(false))), "Unpin").detail(pin)
    } else {
        Item::new(act("pin", Entry::Act(ThreadAct::Pin(true))), "Pin").detail(pin)
    }];
    items.push(if crate::snooze::effective(thread, crate::time::now_ms()) {
        Item::new(act("unsnooze", Entry::Act(ThreadAct::Wake)), "Wake")
    } else {
        let children = snooze_items(session, |id, snooze| {
            snoozes.push((
                id,
                Entry::Act(match snooze {
                    ThreadSnooze::Until(until) => ThreadAct::Snooze(until),
                    ThreadSnooze::Custom => ThreadAct::CustomSnooze,
                }),
            ));
        });
        Item::new("snooze", "Snooze")
            .disabled(!crate::snooze::can_snooze(thread))
            .submenu(children)
    });
    items.push(if crate::thread_list::is_settled(thread) {
        Item::new(
            act("unsettle", Entry::Act(ThreadAct::Unsettle)),
            "Un-settle",
        )
        .detail(settle)
    } else {
        Item::new(act("settle", Entry::Act(ThreadAct::Settle)), "Settle").detail(settle)
    });
    if thread.status == ThreadStatus::Completed {
        items.push(Item::new(
            act("mark-unread", Entry::Act(ThreadAct::MarkUnread)),
            "Mark unread",
        ));
    }
    items.push(Item::new(act("rename", Entry::Rename), "Rename…").separated());
    let regenerating = thread
        .extra
        .get("titleRegeneration")
        .is_some_and(|state| !state.is_null());
    items.push(
        Item::new(
            act("regenerate-title", Entry::Act(ThreadAct::RegenerateTitle)),
            if regenerating {
                "Regenerating…"
            } else {
                "Regenerate title"
            },
        )
        .disabled(regenerating)
        .detail(shortcut("thread.regenerateTitle", "")),
    );
    let mut organize = Vec::new();
    if session.thread_groups() {
        let grouped = crate::thread_list::group(thread).is_some();
        organize.push(Item::new(
            act("group", Entry::Act(ThreadAct::Group)),
            if grouped {
                "Move to group…"
            } else {
                "Add to group…"
            },
        ));
        if grouped {
            organize.push(Item::new(
                act("ungroup", Entry::Act(ThreadAct::Ungroup)),
                "Remove from group",
            ));
        }
    }
    if crate::thread_move::can_move(session, thread) {
        organize.push(
            Item::new(
                act("move-workspace", Entry::Act(ThreadAct::MoveToProject)),
                "Move to project…",
            )
            .disabled(busy),
        );
    }
    if crate::thread_move::can_become_project(session, thread) {
        organize.push(
            Item::new(
                act("turn-into-project", Entry::Act(ThreadAct::TurnIntoProject)),
                "Turn into project",
            )
            .disabled(busy),
        );
    }
    items.extend(submenu_or_single("organize", "Organize", organize));
    let mut copy = vec![
        Item::new(
            act(
                "copy-thread-id",
                Entry::Act(ThreadAct::Copy(thread.id.clone())),
            ),
            "Thread ID",
        ),
        Item::new(
            act("copy-thread", Entry::Act(ThreadAct::CopyReference)),
            "Thread link",
        ),
    ];
    if let Some(branch) = thread.branch.clone() {
        copy.push(
            Item::new(
                act("copy-branch", Entry::Act(ThreadAct::Copy(branch))),
                "Branch",
            )
            .separated(),
        );
    }
    if let Some(root) = thread
        .worktree_path
        .clone()
        .filter(|path| !path.trim().is_empty())
        .or_else(|| session.project_root(&thread.project_id))
    {
        let path = Item::new(act("copy-path", Entry::Act(ThreadAct::Copy(root))), "Path");
        copy.push(if thread.branch.is_none() {
            path.separated()
        } else {
            path
        });
    }
    let copy = Item::new("copy", "Copy").submenu(copy);
    let mut hand_off = Vec::new();
    if crate::thread_move::can_continue_elsewhere(session, thread) {
        hand_off.push(
            Item::new(
                act(
                    "continue-elsewhere",
                    Entry::Act(ThreadAct::ContinueElsewhere),
                ),
                "Continue on another machine…",
            )
            .disabled(busy),
        );
    }
    if crate::guest_share::available(session) {
        hand_off.push(Item::new(
            act("share-guest", Entry::Act(ThreadAct::ShareWithGuest)),
            "Share with guest…",
        ));
    }
    let transfer = submenu_or_single("hand-off", "Hand off", hand_off)
        .into_iter()
        .chain([copy]);
    items.extend(transfer.enumerate().map(
        |(index, item)| {
            if index == 0 { item.separated() } else { item }
        },
    ));
    items.push(
        Item::new(act("archive", Entry::Act(ThreadAct::Archive)), "Archive")
            .disabled(busy)
            .separated(),
    );
    let confirms = crate::settings::store::client_value("confirmThreadDelete", cx);
    items.push(
        Item::new(
            act("delete", Entry::Act(ThreadAct::Delete)),
            if confirms == Value::Bool(false) {
                "Delete"
            } else {
                "Delete…"
            },
        )
        .destructive(),
    );
    entries.extend(snoozes);
    (items, entries)
}
