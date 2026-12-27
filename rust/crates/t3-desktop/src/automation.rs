//! Debug-build driver for proofs on sessions where input can't be injected (KDE Wayland).
//!
//! `T3_DESKTOP_AUTOMATION=<fifo>` makes the app read one command per line from that path and run
//! it through the same handlers its buttons and keys call. A blocked read on a plain thread costs
//! nothing while idle. Release builds compile none of this.

use std::io::BufRead;

use gpui_kit::{AnyWindowHandle, App, AppContext, Entity, WeakEntity, Window};
use t3_client::store::item_request_id;
use t3_client::t3_protocol::common::{ApprovalDecision, ModelSelection};

use crate::workspace::Workspace;

pub fn start(
    path: String,
    window: AnyWindowHandle,
    workspace: WeakEntity<Workspace>,
    cx: &mut App,
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::Builder::new()
        .name("t3-automation".into())
        .spawn(move || {
            // A FIFO is reopened after each writer closes, so commands can be sent one `echo` at
            // a time. A regular file is read once: reopening it would replay it forever.
            loop {
                let Ok(file) = std::fs::File::open(&path) else {
                    return;
                };
                let fifo = is_fifo(&file);
                for line in std::io::BufReader::new(file).lines() {
                    let Ok(line) = line else { break };
                    if tx.send(line).is_err() {
                        return;
                    }
                }
                if !fifo {
                    return;
                }
            }
        })
        .expect("automation thread");
    cx.spawn(async move |cx| {
        while let Some(line) = rx.recv().await {
            let line = line.trim().to_owned();
            if line.is_empty() {
                continue;
            }
            let workspace = workspace.clone();
            let result = cx.update_window(window, |_, window, cx| {
                // `key ctrl-k`: a real keystroke through the keymap and focus, outside the
                // workspace update so its action handlers can run.
                if let Some(keys) = line.strip_prefix("key ") {
                    let Ok(keystroke) = gpui_kit::Keystroke::parse(keys.to_owned().leak()) else {
                        return Ok(Err("key <keystroke>".to_owned()));
                    };
                    window.dispatch_keystroke(keystroke.clone(), cx);
                    // Focused controls answer Enter and Space when the key is let go.
                    let up = gpui_kit::KeyUpEvent { keystroke };
                    window.defer(cx, |window, cx| {
                        window.dispatch_event(gpui_kit::PlatformInput::KeyUp(up), cx);
                    });
                    return Ok(Ok(()));
                }
                workspace.update(cx, |workspace, cx| run(&line, workspace, window, cx))
            });
            let shown = loggable(&line);
            match result {
                Ok(Ok(Ok(()))) => eprintln!("[automation] ok: {shown}"),
                Ok(Ok(Err(error))) => eprintln!("[automation] failed: {shown}: {error}"),
                _ => return,
            }
        }
    })
    .detach();
}

fn is_fifo(file: &std::fs::File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        file.metadata()
            .is_ok_and(|metadata| metadata.file_type().is_fifo())
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        false
    }
}

/// The line as logged: a pairing link or token never reaches stderr.
fn loggable(line: &str) -> &str {
    match line.split_once(' ') {
        Some(("pair", _)) => "pair <redacted>",
        _ => line,
    }
}

fn run(
    line: &str,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut gpui_kit::Context<Workspace>,
) -> Result<(), String> {
    let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
    let session = workspace.session.clone();
    let composer = workspace.composer.clone();
    match command {
        "pair" => {
            let (url, link) = rest.split_once(' ').unwrap_or(("", rest));
            set_input(&workspace.server_input, url, window, cx);
            set_input(&workspace.pairing_input, link, window, cx);
            workspace.pair(cx);
        }
        "select" => session.update(cx, |session, cx| session.select_thread(rest.to_owned(), cx)),
        "select-title" => {
            let id = session
                .read(cx)
                .shell
                .threads
                .values()
                .find(|thread| thread.title.contains(rest))
                .map(|thread| thread.id.clone())
                .ok_or("no thread with that title")?;
            session.update(cx, |session, cx| session.select_thread(id, cx));
        }
        "new-thread" => {
            let project = if rest.is_empty() {
                session.read(cx).current_project(cx)
            } else {
                session
                    .read(cx)
                    .shell
                    .projects
                    .iter()
                    .find(|project| project.id == rest || project.title == rest)
                    .map(|project| project.id.clone())
            }
            .ok_or("no project")?;
            session.update(cx, |session, cx| session.start_draft(project, cx));
        }
        "model" => {
            let (instance, model) = rest.split_once('/').ok_or("model is <instance>/<slug>")?;
            composer.update(cx, |composer, cx| {
                composer.select_model(ModelSelection::new(instance, model), cx);
            });
        }
        "type" => composer.update(cx, |composer, cx| composer.set_text(rest, window, cx)),
        // `insert <text>`: typed at the caret like keystrokes; `menu-key <key>` presses a key the
        // open `@` menu handles (up, down, enter, tab, escape).
        "insert" => composer.update(cx, |composer, cx| composer.insert_text(rest, window, cx)),
        "menu-key" => {
            composer.update(cx, |composer, cx| {
                composer.menu_key(rest, true, false, window, cx)
            });
        }
        // `attach <path>`: as if picked or dropped; `attach-open <n>` and `attach-remove <n>` click
        // the draft's nth attachment.
        "attach" => composer.update(cx, |composer, cx| {
            composer.attach_paths(vec![rest.into()], window, cx);
        }),
        "attach-menu" => {
            composer.update(cx, |composer, cx| composer.toggle_attach_menu(window, cx));
        }
        "attach-open" | "attach-remove" => {
            let index: usize = rest.parse().map_err(|_| "attach-open <n>")?;
            composer.update(cx, |composer, cx| {
                composer.click_attachment(index, command == "attach-remove", window, cx)
            })?;
        }
        "focus" => composer.update(cx, |composer, cx| composer.focus(window, cx)),
        "send" => composer.update(cx, |composer, cx| composer.submit(window, cx)),
        "interrupt" => composer.update(cx, super::composer::Composer::interrupt),
        "approve" | "decline" => {
            let request = pending_card(&session, cx, false).ok_or("no pending approval")?;
            let decision = if command == "approve" {
                ApprovalDecision::Accept
            } else {
                ApprovalDecision::Decline
            };
            session.update(cx, |session, cx| {
                session.respond_approval(request, decision, cx);
            });
        }
        "choose" => {
            let number: usize = rest.parse().map_err(|_| "choose <option number>")?;
            composer.update(cx, |composer, cx| {
                composer.choose_option(number, window, cx)
            })?;
        }
        "theme" => {
            let appearance = match rest {
                "light" => crate::theme::Appearance::Light,
                _ => crate::theme::Appearance::Dark,
            };
            crate::set_appearance(appearance, cx);
        }
        "runtime" => {
            let mode = crate::permissions::MODES.into_iter().find(|mode| {
                crate::ui::runtime_mode_label(*mode)
                    .0
                    .eq_ignore_ascii_case(rest)
            });
            if let Some(mode) = mode {
                session.update(cx, |session, cx| session.pick_runtime_mode(mode, cx));
            }
        }
        "picker" => {
            let open = rest != "close";
            composer.update(cx, |composer, cx| {
                composer.set_picker_open(open, window, cx);
            });
        }
        // `favorite <provider instance> <model slug>`: the star in the model picker.
        "favorite" => {
            let (provider, model) = rest.split_once(' ').ok_or("favorite <provider> <model>")?;
            session.update(cx, |session, cx| {
                session.toggle_favorite(provider, model, cx);
            });
        }
        "picker-tab" => composer.update(cx, |composer, cx| {
            composer.picker_provider = Some(rest.to_owned());
            cx.notify();
        }),
        // `text <characters>`: types into the focused field, one keystroke per character.
        "text" => {
            let text = rest.to_owned();
            window.defer(cx, move |window, cx| {
                for character in text.chars() {
                    let key = character.to_string();
                    window.dispatch_keystroke(
                        gpui_kit::Keystroke {
                            key_char: Some(key.clone()),
                            key,
                            ..Default::default()
                        },
                        cx,
                    );
                }
            });
        }
        // `resize <w> <h>`: the window's content size, for narrow-layout captures.
        "resize" => {
            let mut parts = rest.split_whitespace().map(str::parse::<f32>);
            let (Some(Ok(width)), Some(Ok(height))) = (parts.next(), parts.next()) else {
                return Err("expected <w> <h>".into());
            };
            window.resize(gpui_kit::size(gpui_kit::px(width), gpui_kit::px(height)));
        }
        // `mouse <x> <y>` moves the pointer; `click <x> <y>` also presses and releases the left
        // button there (window coordinates), for hover states and menus.
        "mouse" | "click" | "dclick" | "rclick" => {
            let mut parts = rest.split_whitespace().map(str::parse::<f32>);
            let (Some(Ok(x)), Some(Ok(y))) = (parts.next(), parts.next()) else {
                return Err("expected <x> <y>".into());
            };
            let position = gpui_kit::point(gpui_kit::px(x), gpui_kit::px(y));
            let clicks = match command {
                "mouse" => 0,
                "dclick" => 2,
                _ => 1,
            };
            let button = if command == "rclick" {
                gpui_kit::MouseButton::Right
            } else {
                gpui_kit::MouseButton::Left
            };
            window.defer(cx, move |window, cx| {
                use gpui_kit::{
                    Modifiers, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput,
                };
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: None,
                        modifiers: Modifiers::default(),
                    }),
                    cx,
                );
                for click_count in 1..=clicks {
                    window.dispatch_event(
                        PlatformInput::MouseDown(MouseDownEvent {
                            button,
                            position,
                            modifiers: Modifiers::default(),
                            click_count,
                            first_mouse: false,
                        }),
                        cx,
                    );
                    window.dispatch_event(
                        PlatformInput::MouseUp(MouseUpEvent {
                            button,
                            position,
                            modifiers: Modifiers::default(),
                            click_count,
                        }),
                        cx,
                    );
                }
                window.refresh();
            });
        }
        // `wheel <x> <y> <dy>`: a pixel scroll-wheel event at a window position (inner scrollers).
        // `mods ctrl`: the modifiers held from now on.
        "mods" => {
            let modifiers = gpui_kit::Modifiers {
                control: rest.contains("ctrl"),
                shift: rest.contains("shift"),
                alt: rest.contains("alt"),
                ..Default::default()
            };
            window.defer(cx, move |window, cx| {
                window.dispatch_event(
                    gpui_kit::PlatformInput::ModifiersChanged(gpui_kit::ModifiersChangedEvent {
                        modifiers,
                        capslock: gpui_kit::Capslock::default(),
                    }),
                    cx,
                );
            });
        }
        "wheel" => {
            let mut parts = rest.split_whitespace().map(str::parse::<f32>);
            let (Some(Ok(x)), Some(Ok(y)), Some(Ok(dy))) =
                (parts.next(), parts.next(), parts.next())
            else {
                return Err("expected <x> <y> <dy>".into());
            };
            let position = gpui_kit::point(gpui_kit::px(x), gpui_kit::px(y));
            window.defer(cx, move |window, cx| {
                use gpui_kit::{
                    Modifiers, MouseMoveEvent, PlatformInput, ScrollDelta, ScrollEvent,
                    ScrollSource, TouchPhase,
                };
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: None,
                        modifiers: Modifiers::default(),
                    }),
                    cx,
                );
                window.dispatch_event(
                    PlatformInput::Scroll(ScrollEvent {
                        position,
                        delta: ScrollDelta::Pixels(gpui_kit::point(
                            gpui_kit::px(0.),
                            gpui_kit::px(-dy),
                        )),
                        modifiers: Modifiers::default(),
                        touch_phase: TouchPhase::Moved,
                        source: ScrollSource::Pointer,
                    }),
                    cx,
                );
                window.refresh();
            });
        }
        "activate" => window.activate_window(),
        "scroll-top" => {
            let thread = session.read(cx).thread.clone();
            thread
                .read(cx)
                .list
                .scroll_to(gpui_kit::ListOffset::default());
            // The timeline view is cached: only its model's notify lays the list out again.
            thread.update(cx, |_, cx| cx.notify());
        }
        // `expand fold|group|entry|plan`: opens every closed row of a kind in the timeline.
        "expand" => {
            use crate::timeline::{Row, entry_key, plan_key, subagents_key};
            let thread = session.read(cx).thread.clone();
            thread.update(cx, |thread, cx| {
                let Some(detail) = &thread.detail else {
                    return;
                };
                let keys: Vec<String> = thread
                    .rows()
                    .iter()
                    .flat_map(|row| match (rest, row) {
                        (
                            "fold",
                            Row::Fold {
                                key,
                                expanded: false,
                                ..
                            }
                            | Row::Attempt {
                                key,
                                expanded: false,
                                ..
                            },
                        ) => vec![key.clone()],
                        ("group", Row::Group { group, .. }) if !group.open => {
                            vec![group.key.clone()]
                        }
                        ("entry", Row::Group { group, .. }) if group.open => group
                            .entries
                            .iter()
                            .map(|at| entry_key(&detail.rows[*at].item))
                            .collect(),
                        (
                            "entry",
                            Row::Entry {
                                item, open: false, ..
                            },
                        ) => vec![entry_key(&detail.rows[*item].item)],
                        ("plan", Row::Plan { item, open: false }) => {
                            vec![plan_key(&detail.rows[*item].item)]
                        }
                        ("subagents", Row::Subagents { items, open: false }) => {
                            vec![subagents_key(&detail.rows[items[0]].item)]
                        }
                        _ => Vec::new(),
                    })
                    .filter(|key| !thread.expanded.contains(key))
                    .collect();
                for key in keys {
                    thread.toggle(key, cx);
                }
            });
        }
        "scroll-bottom" => {
            let thread = session.read(cx).thread.clone();
            thread.read(cx).list.scroll_to_end();
            // The timeline view is cached: only its model's notify lays the list out again.
            thread.update(cx, |_, cx| cx.notify());
        }
        // `scroll-run <steps> <px>`: scrolls the timeline by <px> every 8 ms, flipping direction
        // at either end; `type-run <text>`: types one character every 30 ms. Both pair with
        // `frames` for frame timing.
        "scroll-run" => {
            let mut parts = rest.split_whitespace().map(str::parse::<f32>);
            let (Some(Ok(steps)), Some(Ok(step))) = (parts.next(), parts.next()) else {
                return Err("scroll-run <steps> <px>".into());
            };
            let list = session.read(cx).thread.read(cx).list.clone();
            let thread = session.read(cx).thread.clone();
            cx.spawn(async move |_, cx| {
                let mut step = step;
                let mut last = None;
                for _ in 0..steps as usize {
                    list.scroll_by(gpui_kit::px(step));
                    let top = list.logical_scroll_top();
                    if last == Some((top.item_ix, top.offset_in_item)) {
                        step = -step;
                    }
                    last = Some((top.item_ix, top.offset_in_item));
                    thread.update(cx, |_, cx| cx.notify());
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(8))
                        .await;
                }
            })
            .detach();
        }
        "type-run" => {
            let text = rest.to_owned();
            let composer = composer.clone();
            cx.spawn_in(window, async move |_, cx| {
                for ch in text.chars() {
                    let _ = composer.update_in(cx, |composer, window, cx| {
                        composer.insert_text(&ch.to_string(), window, cx);
                    });
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(30))
                        .await;
                }
            })
            .detach();
        }
        // `pressure <json>`: what the first machine says about its load (`HostPressure`).
        "pressure" => {
            let pressure = serde_json::from_str(rest).unwrap_or_default();
            session.update(cx, |session, cx| {
                let key = session.machines[0].key;
                session.machine_mut(key).server_config["hostPressure"] = pressure;
                cx.notify();
            });
        }
        // `toast <plain|success|info|warning|error> <title>[|<description>]`.
        "alerts" => eprintln!(
            "[automation] alerts {}\n{}",
            workspace.notifier.read(cx).describe(),
            workspace.announcer.read(cx).describe()
        ),
        "toast" => {
            let (kind, text) = rest.split_once(' ').unwrap_or((rest, ""));
            let kind = match kind {
                "success" => crate::toast::Kind::Success,
                "info" => crate::toast::Kind::Info,
                "warning" => crate::toast::Kind::Warning,
                "error" => crate::toast::Kind::Error,
                _ => crate::toast::Kind::Plain,
            };
            let (title, description) = text.split_once('|').unwrap_or((text, ""));
            let mut toast = crate::toast::Toast::new(kind, title.to_owned())
                .timeout(std::time::Duration::from_secs(60));
            if !description.is_empty() {
                toast = toast.description(description.to_owned());
            }
            crate::toast::show(toast, cx);
        }
        // `toast-hover on|off`: the pointer resting on the stack (fans it out).
        "toast-hover" => workspace
            .toasts
            .clone()
            .update(cx, |toasts, cx| toasts.set_hovered(rest == "on", cx)),
        "activity" => eprintln!(
            "[automation] activity {}",
            workspace.activity.read(cx).describe()
        ),
        "dump" => {
            let session = session.read(cx);
            eprintln!(
                "[automation] connection={:?} projects={} threads={} selection={:?}",
                session.status,
                session.shell.projects.len(),
                session.shell.threads.len(),
                session.selection
            );
            for project in &session.shell.projects {
                for thread in session.shell.project_threads(&project.id) {
                    eprintln!(
                        "[automation]   {} / {} [{}] {:?}",
                        project.title, thread.title, thread.id, thread.status
                    );
                }
            }
            if let Some(detail) = &session.thread.read(cx).detail {
                eprintln!(
                    "[automation] open thread {} rows={} activity_run={:?} pending={}",
                    detail.thread.id,
                    detail.rows.len(),
                    detail.activity_run().map(|run| run.status),
                    detail.pending_cards().count()
                );
                let runs: Vec<String> = detail
                    .runs
                    .iter()
                    .map(|run| format!("{}:{:?}", run.ordinal, run.status))
                    .collect();
                let model = session.thread.read(cx);
                let top = model.list.logical_scroll_top();
                eprintln!(
                    "[automation] runs [{}] responding={} rows={} list_items={} top={}+{:?}",
                    runs.join(" "),
                    session.responding.len(),
                    model.rows().len(),
                    model.list.item_count(),
                    top.item_ix,
                    top.offset_in_item,
                );
                eprintln!(
                    "[automation] list viewport={:?} item0={:?} follow={} max={:?}",
                    model.list.viewport_bounds(),
                    model.list.bounds_for_item(0),
                    model.list.is_following_tail(),
                    model.list.max_offset_for_scrollbar(),
                );
            }
        }
        // The terminal drawer, through the same handlers as its buttons and keys.
        "terminal" => workspace.toggle_terminal(window, cx),
        "terminal-new" => workspace.terminal.update(cx, |drawer, cx| {
            drawer.new_terminal(crate::terminal::drawer::Owner::Drawer, window, cx);
        }),
        "terminal-panel" => workspace
            .terminal
            .update(cx, |drawer, cx| drawer.open_panel_terminal(window, cx)),
        "terminal-split" => {
            let split = if rest == "vertical" {
                crate::terminal::drawer::Split::Vertical
            } else {
                crate::terminal::drawer::Split::Horizontal
            };
            workspace.terminal.update(cx, |drawer, cx| {
                drawer.split(crate::terminal::drawer::Owner::Drawer, split, window, cx);
            });
        }
        "terminal-height" => {
            let height: f32 = rest.parse().map_err(|_| "terminal-height PX")?;
            workspace
                .terminal
                .update(cx, |drawer, cx| drawer.set_height(height, cx));
        }
        "terminal-close" => workspace.terminal.update(cx, |drawer, cx| {
            drawer.request_close(crate::terminal::drawer::Owner::Drawer, None, cx);
        }),
        // `frames`: logs terminal frame intervals and paint times since the last call.
        "frames" => eprintln!("[frames] {}", crate::frames::summary()),
        // The draft's branch toolbar: `branch-menu`, `branch-mode local|worktree`,
        // `branch-picker`, `branch-search <text>`, `branch-pick <index>`.
        "branch-menu" => workspace
            .branch_toolbar
            .update(cx, |toolbar, cx| toolbar.toggle_menu(window, cx)),
        "branch-mode" => workspace.branch_toolbar.update(cx, |toolbar, cx| {
            toolbar.set_new_worktree(rest == "worktree", cx);
        }),
        // `issues [select <n> | menu <sort|filters|views|host|state> | search <text> |
        // state <name> | filter <open|closed|all> | comment <text> | send | link |
        // link-pick <n> | close]`: opens the Issues page, then drives it.
        "issues" => {
            workspace.session.update(cx, |session, cx| {
                session.open_page(crate::session::Page::Issues, cx);
            });
            let (verb, arg) = rest.split_once(' ').unwrap_or((rest, ""));
            if !verb.is_empty()
                && let Some(issues) = workspace.issues.clone()
            {
                issues.update(cx, |issues, cx| issues.automation(verb, arg, window, cx));
            }
        }
        // `theme-editor [name <text> | color <role> <css> | advanced [off] | pick <role> | css |
        // save | close]`: opens the editor, then drives it.
        "theme-editor" => {
            if let Some(editor) = workspace.theme_editor.clone() {
                editor.update(cx, |editor, cx| editor.automate(rest, window, cx));
            } else {
                let session = crate::theme_editor::Session::default();
                workspace.open_theme_editor(session, window, cx);
            }
        }
        // `theme-add [<verb>]`: opens Add a theme, then drives it (`ThemeAdd::automate`).
        "theme-add" => {
            if let Some(dialog) = workspace.theme_add.clone() {
                dialog.update(cx, |dialog, cx| dialog.automate(rest, window, cx));
            } else {
                workspace.open_theme_add(window, cx);
            }
        }
        // `device-setup [<verb>]`: opens Set up devices, then drives it (`DeviceSetup::automate`).
        "device-setup" => {
            if let Some(dialog) = workspace.device_setup.clone() {
                dialog.update(cx, |dialog, cx| dialog.automate(rest, cx));
            } else {
                workspace.open_device_setup(window, cx);
            }
        }
        // `guest-share [create]`: opens Share with guest for the open thread, then drives it.
        "guest-share" => {
            if let Some(dialog) = workspace.guest_share.clone() {
                dialog.update(cx, |dialog, cx| dialog.create(window, cx));
            } else if let Some(id) = workspace.session.read(cx).surface_thread_id() {
                workspace.open_guest_share(id, window, cx);
            }
        }
        // `workflows [definitions | file <name>]`.
        "workflows" => {
            workspace.session.update(cx, |session, cx| {
                session.open_page(crate::session::Page::Workflows, cx);
            });
            let place = match rest.split_once(' ') {
                Some(("file", name)) => crate::workflows::Place::File(name.to_owned()),
                _ if rest == "definitions" => crate::workflows::Place::Definitions,
                _ => crate::workflows::Place::Runs,
            };
            if let Some(view) = workspace.workflows.clone() {
                view.update(cx, |view, cx| view.go(place, window, cx));
            }
        }
        // `prs [select <n> | menu <sort|filters|views|host> | search <text> | more]`.
        "prs" => {
            workspace.session.update(cx, |session, cx| {
                session.open_page(crate::session::Page::PullRequests, cx);
            });
            let (verb, arg) = rest.split_once(' ').unwrap_or((rest, ""));
            if !verb.is_empty()
                && let Some(view) = workspace.pull_requests.clone()
            {
                view.update(cx, |view, cx| view.automation(verb, arg, window, cx));
            }
        }
        "branch-permissions" => workspace
            .branch_toolbar
            .update(cx, |toolbar, cx| toolbar.toggle_permissions(window, cx)),
        "branch-picker" => workspace
            .branch_toolbar
            .update(cx, |toolbar, cx| toolbar.toggle_picker(false, window, cx)),
        "branch-search" => workspace
            .branch_toolbar
            .update(cx, |toolbar, cx| toolbar.set_query(rest, window, cx)),
        "branch-pick" => {
            let index = rest.parse().map_err(|_| "branch-pick <index>")?;
            workspace
                .branch_toolbar
                .update(cx, |toolbar, cx| toolbar.pick(index, cx));
        }
        "palette" => workspace.toggle_palette(window, cx),
        "welcome" => {
            workspace
                .welcome
                .update(cx, crate::welcome::WelcomeView::open);
            workspace.welcome_open = true;
            cx.notify();
        }
        // `settings [/settings/path]`: opens settings there; `settings-close` closes them.
        "settings" => {
            let path = if rest.is_empty() {
                "/settings/general"
            } else {
                rest
            };
            workspace.open_settings(path, window, cx);
        }
        "settings-close" => workspace.close_settings(window, cx),
        // `custom-snooze <thread-id>`: the "Custom…" snooze dialog.
        "custom-snooze" => workspace.open_custom_snooze(vec![rest.to_owned()], window, cx),
        // `drag <x0> <y0> <x1> <y1>`: press, move in 10 steps, release (map panning).
        // `drop-files <x> <y> <path>` drops a file; `hover-files` leaves it over the window.
        "drop-files" | "hover-files" => {
            let mut parts = rest.splitn(3, ' ');
            let mut number = || parts.next().and_then(|part| part.parse::<f32>().ok());
            let (Some(x), Some(y)) = (number(), number()) else {
                return Err("expected <x> <y> <path>".into());
            };
            let path = std::path::PathBuf::from(parts.next().unwrap_or_default());
            use gpui_kit::{ExternalPaths, FileDropEvent, PlatformInput, point, px};
            let position = point(px(x), px(y));
            let mut events = vec![
                FileDropEvent::Entered {
                    position,
                    paths: ExternalPaths(std::iter::once(path).collect()),
                },
                FileDropEvent::Pending { position },
            ];
            if command == "drop-files" {
                events.push(FileDropEvent::Submit { position });
            }
            dispatch_slowly(
                events.into_iter().map(PlatformInput::FileDrop).collect(),
                window,
                cx,
            );
        }
        // `drag-hold` keeps the button down at the end; `mouse-up` lets go.
        "drag" | "drag-hold" => {
            let points: Vec<f32> = rest
                .split_whitespace()
                .filter_map(|part| part.parse().ok())
                .collect();
            let [x0, y0, x1, y1] = points[..] else {
                return Err("expected <x0> <y0> <x1> <y1>".into());
            };
            use gpui_kit::{
                Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
                PlatformInput, point, px,
            };
            let at = move |t: f32| point(px(x0 + (x1 - x0) * t), px(y0 + (y1 - y0) * t));
            let mut events = vec![
                PlatformInput::MouseMove(MouseMoveEvent {
                    position: at(0.),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }),
                PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: at(0.),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }),
            ];
            events.extend((1..=10).map(|step| {
                PlatformInput::MouseMove(MouseMoveEvent {
                    position: at(step as f32 / 10.),
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::default(),
                })
            }));
            if command == "drag" {
                events.push(PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position: at(1.),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                }));
            }
            dispatch_slowly(events, window, cx);
        }
        "mouse-up" => {
            use gpui_kit::{Modifiers, MouseButton, MouseUpEvent, PlatformInput};
            let up = PlatformInput::MouseUp(MouseUpEvent {
                button: MouseButton::Left,
                position: window.mouse_position(),
                modifiers: Modifiers::default(),
                click_count: 1,
            });
            dispatch_slowly(vec![up], window, cx);
        }
        // `sched-new`, `sched-template <index|title>`, `sched-edit <title>`,
        // `sched-deliveries <title>`, `sched-save`, `sched-close`.
        verb if verb.starts_with("sched-") => {
            let settings = workspace.settings.clone().ok_or("settings closed")?;
            let verb = verb.trim_start_matches("sched-").to_owned();
            settings.update(cx, |settings, cx| {
                crate::settings::scheduled_automation(settings, &verb, rest, cx)
            })?;
        }
        "settings-search" => {
            let settings = workspace.settings.clone().ok_or("settings closed")?;
            settings.update(cx, |settings, cx| settings.set_search(rest, window, cx));
        }
        "settings-scroll" => {
            let settings = workspace.settings.clone().ok_or("settings closed")?;
            let y: f32 = rest.parse().map_err(|_| "settings-scroll <px>")?;
            settings.update(cx, |settings, cx| {
                settings
                    .scroll
                    .set_offset(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-y)));
                cx.notify();
            });
        }
        "palette-search" => {
            let palette = workspace.palette.clone().ok_or("palette closed")?;
            palette.update(cx, |palette, cx| palette.set_query(rest, window, cx));
        }
        "palette-key" => {
            let palette = workspace.palette.clone().ok_or("palette closed")?;
            palette.update(cx, |palette, cx| palette.key(rest, window, cx));
        }
        // `confirm` / `cancel`: answers the open confirmation dialog.
        "confirm" | "cancel" => workspace.answer_confirm(command == "confirm", window, cx),
        // `terminal-type <text>`: `\n` becomes Enter.
        "terminal-type" => {
            let data = rest.replace("\\n", "\r");
            workspace
                .terminal
                .update(cx, |drawer, cx| drawer.write_active(data, cx));
        }
        // The right panel and its Device surface, through the same handlers as the UI.
        "right-panel" => {
            let open = workspace.right_panel.read(cx).is_open(cx);
            match rest {
                "maximize" => workspace
                    .right_panel
                    .update(cx, crate::right_panel::RightPanel::toggle_maximized),
                "close-tab" => workspace
                    .right_panel
                    .update(cx, crate::right_panel::RightPanel::close_active),
                "add-menu" => workspace
                    .right_panel
                    .update(cx, |panel, cx| panel.open_add_menu(window, cx)),
                _ if open != (rest != "close") => workspace.toggle_right_panel(cx),
                _ => {}
            }
        }
        "device-surface" => workspace.right_panel.update(cx, |panel, cx| {
            panel.open(crate::right_panel::Surface::Device, cx);
        }),
        // `diff [branch|unstaged|latest|turn RUN|commit SHA]`: opens the Diff surface on a scope.
        "diff" => {
            workspace.right_panel.update(cx, |panel, cx| {
                panel.open(crate::right_panel::Surface::Diff, cx);
            });
            let diff = workspace.right_panel.read(cx).diff.clone();
            let mut words = rest.split_whitespace();
            let choice = match (words.next(), words.next()) {
                (Some("branch"), _) => Some(crate::diff::Choice::Branch),
                (Some("unstaged"), _) => Some(crate::diff::Choice::Unstaged),
                (Some("latest"), _) => Some(crate::diff::Choice::LatestTurn),
                (Some("turn"), Some(count)) => {
                    let count: i64 = count.parse().map_err(|_| "turn N")?;
                    diff.read(cx)
                        .turns()
                        .iter()
                        .find(|turn| turn.count == count)
                        .map(|turn| crate::diff::Choice::Turn(turn.run.clone()))
                }
                (Some("commit"), Some(sha)) => Some(crate::diff::Choice::Commit(sha.to_owned())),
                _ => None,
            };
            if let Some(choice) = choice {
                diff.update(cx, |diff, cx| diff.select(choice, cx));
            }
        }
        // `diff-do expand-all|split|stacked|wrap|nowrap|tree|notree|refresh|file N|menu M|base REF`.
        "diff-do" => {
            let diff = workspace.right_panel.read(cx).diff.clone();
            let (verb, arg) = rest.split_once(' ').unwrap_or((rest, ""));
            diff.update(cx, |diff, cx| diff.automate(verb, arg, window, cx))?;
        }
        // `files [PATH] [kept]`: the Files tree, or PATH as a (preview) file tab.
        "files" => {
            let (path, kept) = rest
                .strip_suffix(" kept")
                .map_or((rest, false), |path| (path, true));
            workspace.right_panel.update(cx, |panel, cx| {
                if path.is_empty() {
                    panel.open(crate::right_panel::Surface::Files, cx);
                } else {
                    panel.open_file(path, kept, cx);
                }
            });
        }
        // `files-do click|key|search|explorer|toggle-all|wrap|crumb|refresh|menu ARG`.
        "files-do" => {
            let files = workspace.right_panel.read(cx).files.clone();
            let (verb, arg) = rest.split_once(' ').unwrap_or((rest, ""));
            files.update(cx, |files, cx| files.automate(verb, arg, window, cx))?;
        }
        "device-refresh" => workspace
            .right_panel
            .read(cx)
            .device
            .clone()
            .update(cx, crate::device_panel::DevicePanel::refresh),
        "device-open" => workspace
            .right_panel
            .read(cx)
            .device
            .clone()
            .update(cx, |panel, cx| panel.open_device(rest, cx)),
        "device-3d" => workspace
            .right_panel
            .read(cx)
            .device
            .clone()
            .update(cx, |panel, cx| {
                panel.set_phone_view(!rest.eq_ignore_ascii_case("off"), cx);
            }),
        "device-stop" => workspace
            .right_panel
            .read(cx)
            .device
            .clone()
            .update(cx, |panel, cx| panel.stop_device(rest, cx)),
        "device-close" => {
            let power_off = rest == "power-off";
            workspace
                .right_panel
                .read(cx)
                .device
                .clone()
                .update(cx, |panel, cx| panel.close_device(power_off, cx));
        }
        "device-button" => workspace
            .right_panel
            .read(cx)
            .device
            .clone()
            .update(cx, |panel, cx| panel.press(rest, cx)),
        "device-type" => workspace
            .right_panel
            .read(cx)
            .device
            .clone()
            .update(cx, |panel, cx| panel.type_text(rest, cx)),
        "device-key" => workspace
            .right_panel
            .read(cx)
            .device
            .clone()
            .update(cx, |panel, cx| panel.press_key(rest, cx)),
        // `device-tap X Y` and `device-swipe X1 Y1 X2 Y2 [ms]` in normalized 0..1 coordinates.
        "device-tap" | "device-swipe" => {
            let numbers: Vec<f32> = rest
                .split_whitespace()
                .map(str::parse)
                .collect::<Result<_, _>>()
                .map_err(|_| "coordinates are numbers from 0 to 1")?;
            let (from, to, ms) = match (command, numbers.as_slice()) {
                ("device-tap", [x, y]) => ((*x, *y), (*x, *y), 60),
                ("device-swipe", [x1, y1, x2, y2]) => ((*x1, *y1), (*x2, *y2), 400),
                ("device-swipe", [x1, y1, x2, y2, ms]) => ((*x1, *y1), (*x2, *y2), *ms as u64),
                _ => return Err("device-tap X Y | device-swipe X1 Y1 X2 Y2 [ms]".into()),
            };
            let panel = workspace.right_panel.read(cx).device.clone();
            panel.update(cx, |panel, cx| {
                panel.touch(crate::device_stream::Phase::Begin, from.0, from.1, cx);
            });
            // A real gesture spans time: the move and release follow on a timer.
            cx.spawn(async move |_, cx| {
                const STEPS: u64 = 4;
                for step in 1..=STEPS {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(ms / STEPS))
                        .await;
                    let t = step as f32 / STEPS as f32;
                    let (x, y) = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
                    let phase = if step == STEPS {
                        crate::device_stream::Phase::End
                    } else {
                        crate::device_stream::Phase::Move
                    };
                    panel.update(cx, |panel, cx| panel.touch(phase, x, y, cx));
                }
            })
            .detach();
        }
        "device-screenshot" => workspace
            .right_panel
            .read(cx)
            .device
            .clone()
            .update(cx, crate::device_panel::DevicePanel::screenshot),
        // `device-action {"type":"setOrientation","value":"landscape_left"}`: a rail control.
        "device-action" => {
            let body =
                serde_json::from_str(rest).map_err(|e| format!("device-action JSON: {e}"))?;
            workspace
                .right_panel
                .read(cx)
                .device
                .clone()
                .update(cx, |panel, cx| panel.act(body, cx));
        }
        other => return Err(format!("unknown command {other}")),
    }
    Ok(())
}

fn set_input(
    input: &Entity<gpui_kit::component::input::InputState>,
    value: &str,
    window: &mut Window,
    cx: &mut gpui_kit::Context<Workspace>,
) {
    input.update(cx, |input, cx| {
        input.set_value(value.to_owned(), window, cx);
    });
}

/// The oldest pending approval (or question) request id on the open thread.
fn pending_card(
    session: &Entity<crate::session::Session>,
    cx: &App,
    question: bool,
) -> Option<String> {
    let model = session.read(cx).thread.read(cx);
    let detail = model.detail.as_ref()?;
    detail
        .pending_cards()
        .find(|(request, _)| request.is_question() == question)
        .and_then(|(_, item)| item_request_id(item).map(str::to_owned))
}

/// One event per frame, like a real pointer: a press can arm listeners that only the next paint
/// registers.
fn dispatch_slowly(
    events: Vec<gpui_kit::PlatformInput>,
    window: &mut Window,
    cx: &mut gpui_kit::Context<Workspace>,
) {
    cx.spawn_in(window, async move |_, cx| {
        for event in events {
            let _ = cx.update(|window, cx| {
                window.dispatch_event(event, cx);
                window.refresh();
            });
            cx.background_executor()
                .timer(std::time::Duration::from_millis(40))
                .await;
        }
    })
    .detach();
}
