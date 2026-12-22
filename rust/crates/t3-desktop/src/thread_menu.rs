//! What can be done to a thread from the command palette and the sidebar row's menu
//! (`threadActionMenu.logic.ts`, `buildSidebarThreadMenuItems`).

use gpui_kit::{App, Context, Entity};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::{ThreadShell, ThreadStatus};

use crate::context_menu::Item;
use crate::session::Session;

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
    RegenerateTitle,
    MarkUnread,
    AutoSettle(bool),
    Copy(String),
    Archive,
    Delete,
    RestartSession,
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
        ThreadAct::Pin(pinned) => {
            session.update(cx, |session, cx| session.set_pinned(thread_id, pinned, cx));
        }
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
        ThreadAct::Archive => {
            session.update(cx, |session, cx| session.archive(thread_id, cx));
        }
        ThreadAct::Delete => {
            session.update(cx, |_, cx| {
                cx.emit(crate::session::RequestDeleteThread(thread_id));
            });
            return None;
        }
        // The workspace closes the palette and opens the dialog.
        ThreadAct::CustomSnooze => {
            session.update(cx, |_, cx| {
                cx.emit(crate::session::RequestCustomSnooze(thread_id));
            });
            return None;
        }
        ThreadAct::ShareWithGuest => {
            session.update(cx, |_, cx| {
                cx.emit(crate::session::RequestGuestShare(thread_id));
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

/// What a row of the sidebar menu does.
pub enum Entry {
    Act(ThreadAct),
    Rename,
}

const SNOOZE_IDS: [&str; 8] = [
    "snooze:0", "snooze:1", "snooze:2", "snooze:3", "snooze:4", "snooze:5", "snooze:6", "snooze:7",
];

/// The sidebar row menu and what each of its ids does: status, edit, share and copy, remove.
/// Groups, moving a thread and pop-out windows are not in this client, so their items are not
/// offered; "Hand off" then holds one item, which the web shows directly.
pub fn sidebar_items(
    session: &Session,
    thread: &ThreadShell,
    cx: &App,
) -> (Vec<Item>, Vec<(&'static str, Entry)>) {
    let mut entries = Vec::new();
    let mut act = |id: &'static str, entry: Entry| {
        entries.push((id, entry));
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
    let busy = matches!(
        thread.status,
        ThreadStatus::Preparing | ThreadStatus::Starting | ThreadStatus::Running
    );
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
        let presets =
            crate::snooze::presets(session.snooze_presets.as_ref(), crate::time::now_ms());
        let mut children: Vec<Item> = SNOOZE_IDS
            .into_iter()
            .zip(presets)
            .map(|(id, preset)| {
                act(id, Entry::Act(ThreadAct::Snooze(preset.until)));
                Item::new(id, preset.label).detail((!preset.when.is_empty()).then_some(preset.when))
            })
            .collect();
        children.push(
            Item::new(
                act("snooze:custom", Entry::Act(ThreadAct::CustomSnooze)),
                "Custom…",
            )
            .separated(),
        );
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
    if crate::guest_share::available(session) {
        items.push(
            Item::new(
                act("share-guest", Entry::Act(ThreadAct::ShareWithGuest)),
                "Share with guest…",
            )
            .separated(),
        );
        items.push(copy);
    } else {
        items.push(copy.separated());
    }
    items.push(
        Item::new(act("archive", Entry::Act(ThreadAct::Archive)), "Archive")
            .disabled(busy)
            .separated(),
    );
    items.push(Item::new(act("delete", Entry::Act(ThreadAct::Delete)), "Delete…").destructive());
    (items, entries)
}
