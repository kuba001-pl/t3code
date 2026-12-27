//! What can be done to a thread from the command palette and the sidebar row's menu
//! (`threadActionMenu.logic.ts`, `buildSidebarThreadMenuItems`).

use gpui_kit::{App, Context, Entity, SharedString};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::{ThreadShell, ThreadStatus};

use crate::context_menu::Item;
use crate::i18n::t;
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
    ProjectSettings,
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
        (
            thread.title.clone(),
            session.machine(thread.server).saved.id.clone(),
        )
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
            crate::copy_reference::CopyTarget::thread(environment.as_deref(), &thread_id, &title)
                .copy(cx);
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
                t("Failed to regenerate thread title"),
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
                t("Failed to update auto-settle"),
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
                cx.emit(crate::session::RequestThreadMove {
                    thread: thread_id,
                    to: crate::session::Whereto::Project(None),
                });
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
        ThreadAct::ProjectSettings => {
            let project = session.read(cx).shell.threads.get(&thread_id)?;
            let project = project.project_id.clone();
            session.update(cx, |_, cx| {
                cx.emit(crate::session::OpenProjectSettings(project));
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
    let custom = Item::new("snooze:custom", t("Custom…"));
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

impl From<ThreadSnooze> for Entry {
    fn from(snooze: ThreadSnooze) -> Self {
        Self::Act(match snooze {
            ThreadSnooze::Until(until) => ThreadAct::Snooze(until),
            ThreadSnooze::Custom => ThreadAct::CustomSnooze,
        })
    }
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

/// The groups a thread can join.
fn joinable_groups(session: &Session, thread: &ThreadShell) -> Vec<Group> {
    let own = crate::thread_list::group(thread);
    let mut groups = crate::thread_list::groups(&session.shell);
    groups.retain(|group| own.as_ref().is_none_or(|own| own.id != group.id));
    groups
}

pub fn regenerating(thread: &ThreadShell) -> bool {
    let state = thread.extra.get("titleRegeneration");
    state.is_some_and(|state| !state.is_null())
}

/// `copyChildren`: the thread's identifiers, then its workspace.
fn copy_items(session: &Session, thread: &ThreadShell) -> Vec<(Item, ThreadAct)> {
    let mut items = vec![
        (
            Item::new("copy-thread-id", t("Thread ID")).icon("hash"),
            ThreadAct::Copy(thread.id.clone()),
        ),
        (
            Item::new("copy-thread", t("Thread link")).icon("message-square"),
            ThreadAct::CopyReference,
        ),
    ];
    let own = thread.worktree_path.clone();
    let root = own
        .filter(|path| !path.trim().is_empty())
        .or_else(|| session.project_root(&thread.project_id));
    let mut workspace = Vec::new();
    if let Some(branch) = thread.branch.clone() {
        let item = Item::new(
            "copy-branch",
            crate::i18n::meaning(0xe33e_526a_47f7_ef55, "Branch"),
        )
        .icon("git-branch");
        workspace.push((item, ThreadAct::Copy(branch)));
    }
    if let Some(root) = root {
        let item = Item::new("copy-path", t("Path")).icon("folder");
        workspace.push((item, ThreadAct::Copy(root)));
    }
    if let Some((first, _)) = workspace.first_mut() {
        first.separator_before = true;
    }
    items.extend(workspace);
    items
}

/// `THREAD_ACTION_SHORTCUTS`: the command that runs a menu entry on the open thread, and its
/// default keys.
pub fn action_shortcut(id: &str) -> Option<(&'static str, &'static str)> {
    match id {
        "pin" | "unpin" => Some(("thread.pin", "mod+shift+p")),
        "settle" | "unsettle" => Some(("thread.settle", "mod+shift+s")),
        "regenerate-title" => Some(("thread.regenerateTitle", "")),
        _ => None,
    }
}

/// `threadActionRequiresOperate`: every action but the ones that only read or stay on this device.
fn changes_thread(id: &str) -> bool {
    !matches!(
        id,
        "organize"
            | "hand-off"
            | "new-thread-on-branch"
            | "project-settings"
            | "mark-unread"
            | "share-guest"
            | "copy"
            | "copy-path"
            | "copy-branch"
            | "copy-thread"
            | "copy-thread-id"
    )
}

/// `lockForReadOnly`, where this app may not change the machine's threads.
fn lock_items(items: &mut [Item]) {
    for item in items {
        lock_items(&mut item.children);
        let empty = !item.children.is_empty() && item.children.iter().all(|child| child.disabled);
        item.disabled |= empty || changes_thread(&item.id);
    }
}

fn is_read_only(session: &Session, thread: &ThreadShell) -> bool {
    let machine = session.machine(thread.server);
    machine.grants.deny("orchestration:operate")
}

/// `buildThreadActionMenuItems`: the open thread's menu, which its title and the palette show.
pub fn header_items(
    session: &Session,
    thread: &ThreadShell,
    cx: &App,
) -> (Vec<Item>, Vec<(SharedString, Entry)>) {
    let busy = busy(thread);
    let mut entries: Vec<(SharedString, Entry)> = Vec::new();
    let mut snoozes: Vec<(SharedString, Entry)> = Vec::new();
    let mut add = |id: &str, label: &str, glyph: &'static str, act: ThreadAct| {
        let id = SharedString::from(id.to_owned());
        let detail = action_shortcut(&id)
            .and_then(|(command, default)| crate::keybindings::shortcut(command, default, cx))
            .filter(|spec| !spec.is_empty())
            .map(|spec| crate::keybindings::label(&spec));
        entries.push((id.clone(), Entry::Act(act)));
        Item::new(id, label.to_owned()).icon(glyph).detail(detail)
    };
    let mut items = Vec::new();
    if let Some(branch) = &thread.branch {
        items.push(add(
            "new-thread-on-branch",
            &tr!("New thread on {branch}", branch),
            "message-square-plus",
            ThreadAct::NewOnBranch,
        ));
    }
    items.push(if crate::thread_list::is_pinned(thread) {
        add("unpin", t("Unpin thread"), "pin-off", ThreadAct::Pin(false))
    } else {
        add("pin", t("Pin thread"), "pin", ThreadAct::Pin(true))
    });
    items.push(if crate::thread_list::is_settled(thread) {
        let act = ThreadAct::Unsettle;
        add("unsettle", t("Un-settle thread"), "circle-check", act)
    } else {
        add(
            "settle",
            t("Settle thread"),
            "circle-check",
            ThreadAct::Settle,
        )
    });
    items.push(if crate::snooze::effective(thread, crate::time::now_ms()) {
        add("unsnooze", t("Wake thread"), "clock", ThreadAct::Wake)
    } else {
        let children = snooze_items(session, |id, snooze| snoozes.push((id, snooze.into())));
        Item::new(
            "snooze",
            crate::i18n::meaning(0x05c1_a270_adf3_cba8, "Snooze"),
        )
        .icon("clock")
        .disabled(!crate::snooze::can_snooze(thread))
        .submenu(children)
    });
    if session.machine(thread.server).thread_groups() {
        let grouped = crate::thread_list::group(thread).is_some();
        let label = if grouped {
            t("Move to group")
        } else {
            t("Add to group")
        };
        let groups = joinable_groups(session, thread);
        items.push(if groups.is_empty() {
            let label = format!("{label}…");
            add("group", &label, "list-tree", ThreadAct::Group)
        } else {
            let mut children: Vec<Item> = groups
                .into_iter()
                .map(|group| Item {
                    icon: None,
                    ..add(
                        &format!("group:{}", group.id),
                        &group.name.clone(),
                        "list-tree",
                        ThreadAct::JoinGroup(group),
                    )
                })
                .collect();
            let new = add("group", t("New group…"), "list-tree", ThreadAct::Group);
            children.push(Item { icon: None, ..new }.separated());
            Item::new("groups", label)
                .icon("list-tree")
                .submenu(children)
        });
        if grouped {
            let act = ThreadAct::Ungroup;
            items.push(add("ungroup", t("Remove from group"), "ungroup", act));
        }
    }
    items.push(
        Item::new("rename", t("Rename thread"))
            .icon("pencil")
            .separated(),
    );
    let regenerating = regenerating(thread);
    let label = if regenerating {
        t("Regenerating…")
    } else {
        t("Regenerate title")
    };
    let act = ThreadAct::RegenerateTitle;
    items.push(add("regenerate-title", label, "refresh-cw", act).disabled(regenerating));
    if thread.status == ThreadStatus::Completed {
        let act = ThreadAct::MarkUnread;
        items.push(add("mark-unread", t("Mark unread"), "mail-open", act));
    }
    if crate::guest_share::available(session) {
        let act = ThreadAct::ShareWithGuest;
        items.push(add("share-guest", t("Share with guest"), "user-plus", act));
    }
    if crate::thread_move::can_move(session, thread) {
        let act = ThreadAct::MoveToProject;
        items.push(add("move-workspace", t("Move to project…"), "folder", act).disabled(busy));
    }
    if crate::thread_move::can_continue_elsewhere(session, thread) {
        let label = t("Continue on another machine…");
        let act = ThreadAct::ContinueElsewhere;
        items.push(add("continue-elsewhere", label, "monitor-up", act).disabled(busy));
    }
    if crate::thread_move::can_become_project(session, thread) {
        let act = ThreadAct::TurnIntoProject;
        let item = add(
            "turn-into-project",
            t("Turn into project"),
            "folder-plus",
            act,
        );
        items.push(item.disabled(busy));
    }
    let disabled_at = thread.extra.get("autoSettleDisabledAt");
    let follows = disabled_at.is_none_or(Value::is_null);
    let choice = |item: Item, checked: bool| Item { icon: None, ..item }.checked(checked);
    let on = add(
        "auto-settle:enabled",
        t("Follow settings"),
        "timer",
        ThreadAct::AutoSettle(true),
    );
    let off = add(
        "auto-settle:disabled",
        t("Never"),
        "timer",
        ThreadAct::AutoSettle(false),
    );
    items.push(
        Item::new("auto-settle", t("Auto-settle behavior"))
            .icon("timer")
            .submenu(vec![choice(on, follows), choice(off, !follows)]),
    );
    let settings = add(
        "project-settings",
        t("Project settings"),
        "settings",
        ThreadAct::ProjectSettings,
    );
    let archive = add(
        "archive",
        t("Archive thread"),
        "archive",
        ThreadAct::Archive,
    );
    let delete = add(
        "delete",
        crate::i18n::meaning(0x22cd_d22b_ba83_0acc, "Delete"),
        "trash-2",
        ThreadAct::Delete,
    );
    let copy = copy_items(session, thread).into_iter().map(|(item, act)| {
        entries.push((item.id.clone(), Entry::Act(act)));
        item
    });
    items.push(
        Item::new("copy", t("Copy"))
            .icon("copy")
            .submenu(copy.collect())
            .separated(),
    );
    items.push(settings);
    items.push(archive.disabled(busy).separated());
    items.push(delete.destructive());
    entries.push(("rename".into(), Entry::Rename));
    entries.extend(snoozes);
    if is_read_only(session, thread) {
        lock_items(&mut items);
    }
    (items, entries)
}

/// The sidebar row menu and what each of its ids does: status, edit and organize, transfer and
/// copy, remove.
pub fn sidebar_items(
    session: &Session,
    thread: &ThreadShell,
    cx: &mut App,
) -> (Vec<Item>, Vec<(SharedString, Entry)>) {
    let mut entries: Vec<(SharedString, Entry)> = Vec::new();
    let (mut snoozes, mut copies) = (Vec::new(), Vec::new());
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
        Item::new(act("unpin", Entry::Act(ThreadAct::Pin(false))), t("Unpin")).detail(pin)
    } else {
        Item::new(act("pin", Entry::Act(ThreadAct::Pin(true))), t("Pin")).detail(pin)
    }];
    items.push(if crate::snooze::effective(thread, crate::time::now_ms()) {
        Item::new(
            act("unsnooze", Entry::Act(ThreadAct::Wake)),
            crate::i18n::meaning(0x7e90_2de2_e09b_5afc, "Wake"),
        )
    } else {
        let children = snooze_items(session, |id, snooze| snoozes.push((id, snooze.into())));
        Item::new(
            "snooze",
            crate::i18n::meaning(0x05c1_a270_adf3_cba8, "Snooze"),
        )
        .disabled(!crate::snooze::can_snooze(thread))
        .submenu(children)
    });
    items.push(if crate::thread_list::is_settled(thread) {
        Item::new(
            act("unsettle", Entry::Act(ThreadAct::Unsettle)),
            t("Un-settle"),
        )
        .detail(settle)
    } else {
        Item::new(act("settle", Entry::Act(ThreadAct::Settle)), t("Settle")).detail(settle)
    });
    if thread.status == ThreadStatus::Completed {
        items.push(Item::new(
            act("mark-unread", Entry::Act(ThreadAct::MarkUnread)),
            t("Mark unread"),
        ));
    }
    items.push(Item::new(act("rename", Entry::Rename), t("Rename…")).separated());
    let regenerating = regenerating(thread);
    items.push(
        Item::new(
            act("regenerate-title", Entry::Act(ThreadAct::RegenerateTitle)),
            if regenerating {
                t("Regenerating…")
            } else {
                t("Regenerate title")
            },
        )
        .disabled(regenerating)
        .detail(shortcut("thread.regenerateTitle", "")),
    );
    let mut organize = Vec::new();
    if session.machine(thread.server).thread_groups() {
        let grouped = crate::thread_list::group(thread).is_some();
        organize.push(Item::new(
            act("group", Entry::Act(ThreadAct::Group)),
            if grouped {
                t("Move to group…")
            } else {
                t("Add to group…")
            },
        ));
        if grouped {
            organize.push(Item::new(
                act("ungroup", Entry::Act(ThreadAct::Ungroup)),
                t("Remove from group"),
            ));
        }
    }
    if crate::thread_move::can_move(session, thread) {
        organize.push(
            Item::new(
                act("move-workspace", Entry::Act(ThreadAct::MoveToProject)),
                t("Move to project…"),
            )
            .disabled(busy),
        );
    }
    if crate::thread_move::can_become_project(session, thread) {
        organize.push(
            Item::new(
                act("turn-into-project", Entry::Act(ThreadAct::TurnIntoProject)),
                t("Turn into project"),
            )
            .disabled(busy),
        );
    }
    items.extend(submenu_or_single(
        "organize",
        crate::i18n::meaning(0xfcde_c250_6ba5_2c87, "Organize"),
        organize,
    ));
    let copy: Vec<Item> = copy_items(session, thread)
        .into_iter()
        .map(|(item, act)| {
            copies.push((item.id.clone(), Entry::Act(act)));
            Item { icon: None, ..item }
        })
        .collect();
    let copy = Item::new("copy", t("Copy")).submenu(copy);
    let mut hand_off = Vec::new();
    if crate::thread_move::can_continue_elsewhere(session, thread) {
        hand_off.push(
            Item::new(
                act(
                    "continue-elsewhere",
                    Entry::Act(ThreadAct::ContinueElsewhere),
                ),
                t("Continue on another machine…"),
            )
            .disabled(busy),
        );
    }
    if crate::guest_share::available(session) {
        hand_off.push(Item::new(
            act("share-guest", Entry::Act(ThreadAct::ShareWithGuest)),
            t("Share with guest…"),
        ));
    }
    let transfer = submenu_or_single("hand-off", t("Hand off"), hand_off)
        .into_iter()
        .chain([copy]);
    items.extend(transfer.enumerate().map(
        |(index, item)| {
            if index == 0 { item.separated() } else { item }
        },
    ));
    items.push(
        Item::new(act("archive", Entry::Act(ThreadAct::Archive)), t("Archive"))
            .disabled(busy)
            .separated(),
    );
    let confirms = crate::settings::store::client_value("confirmThreadDelete", cx);
    items.push(
        Item::new(
            act("delete", Entry::Act(ThreadAct::Delete)),
            if confirms == Value::Bool(false) {
                crate::i18n::meaning(0x22cd_d22b_ba83_0acc, "Delete")
            } else {
                t("Delete…")
            },
        )
        .destructive(),
    );
    entries.extend(snoozes);
    entries.extend(copies);
    if is_read_only(session, thread) {
        lock_items(&mut items);
    }
    (items, entries)
}
