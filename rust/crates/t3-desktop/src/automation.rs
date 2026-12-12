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
            for _ in 0..4 {
                let current = session.read(cx).draft_runtime_mode;
                if crate::ui::runtime_mode_label(current)
                    .0
                    .eq_ignore_ascii_case(rest)
                {
                    break;
                }
                session.update(cx, super::session::Session::cycle_draft_runtime_mode);
            }
        }
        "picker" => {
            let open = rest != "close";
            composer.update(cx, |composer, cx| composer.set_picker_open(open, cx));
        }
        "activate" => window.activate_window(),
        "scroll-top" => {
            let list = session.read(cx).thread.read(cx).list.clone();
            list.scroll_to(gpui_kit::ListOffset::default());
            cx.notify();
        }
        "dump" => {
            let session = session.read(cx);
            eprintln!(
                "[automation] connection={:?} projects={} threads={} selection={:?}",
                session.connection,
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
                eprintln!(
                    "[automation] runs [{}] responding={} rows={}",
                    runs.join(" "),
                    session.responding.len(),
                    session.thread.read(cx).rows().len()
                );
            }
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
