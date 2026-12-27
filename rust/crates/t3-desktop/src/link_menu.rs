//! The menus of a file chip and of a web link in a message (`MarkdownFileLink`,
//! `externalLinkContextMenu.ts`). One of them is open at a time, drawn over the window.

use gpui_kit::{
    ClipboardItem, Context, Entity, EventEmitter, FocusHandle, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Pixels, Point, Render, Subscription, Window,
    div,
};
use serde_json::{Value, json};

use crate::context_menu::{self, Item, KeyOutcome, MenuState};
use crate::editors::OpensBy;
use crate::file_link;
use crate::i18n::t;
use crate::pr_detail::PrRef;
use crate::session::{Selection, Session};
use crate::ui::theme;

/// What was pressed.
#[derive(Clone)]
pub enum Target {
    /// A file as the message writes it, with its position.
    File(String),
    Page(String),
}

/// A right click on a link of a message.
pub struct Open {
    pub target: Target,
    pub at: Point<Pixels>,
}

impl EventEmitter<Open> for Session {}

pub enum Request {
    TurnFile { run: String, path: String },
    Download(String),
}

struct Shown {
    menu: MenuState,
    target: Target,
    /// The turn whose diff has the file.
    turn: Option<(String, String)>,
    restore: Option<FocusHandle>,
}

pub struct LinkMenu {
    session: Entity<Session>,
    focus: FocusHandle,
    shown: Option<Shown>,
    _opened: Subscription,
}

impl EventEmitter<Request> for LinkMenu {}

impl LinkMenu {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let opened = cx.subscribe_in(&session, window, |this, _, event: &Open, window, cx| {
            this.open(event, window, cx);
        });
        Self {
            session,
            focus: cx.focus_handle(),
            shown: None,
            _opened: opened,
        }
    }

    fn open(&mut self, event: &Open, window: &mut Window, cx: &mut Context<Self>) {
        let (items, turn) = match &event.target {
            Target::File(target) => self.file_items(target, cx),
            Target::Page(url) => (self.page_items(url, cx), None),
        };
        self.shown = Some(Shown {
            menu: MenuState::new(items, event.at),
            target: event.target.clone(),
            turn,
            restore: window.focused(cx),
        });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn file_items(
        &self,
        target: &str,
        cx: &mut Context<Self>,
    ) -> (Vec<Item>, Option<(String, String)>) {
        let choice = (self.session).update(cx, |session, cx| session.editor_choice(cx));
        let session = self.session.read(cx);
        let root = session.workspace_folder().unwrap_or_default();
        let place = file_link::Place::of(target, &root);
        let inside = place.inside(&root);
        let turn = inside.and_then(|path| self.turn_of(path, cx));
        let mut items = Vec::new();
        if crate::chat_images::names_picture(&place.path)
            && crate::chat_images::source_of(&place.path, cx).is_some()
        {
            items.push(Item::new("preview-media", t("Preview media")));
        }
        if turn.is_some() {
            items.push(Item::new("open-in-diff", t("Open diff")));
        }
        if choice.by == OpensBy::Server {
            if let Some(editor) = choice.preferred {
                let label = match editor {
                    "file-manager" => t("Open in editor").to_owned(),
                    editor => tr!("Open in {editor}", editor = crate::editors::label(editor)),
                };
                items.push(Item::new("open", label));
            }
            if session.reveals_files() {
                let label = crate::files::reveal_label(&session.server_config);
                items.push(Item::new("reveal", label));
            }
        }
        if !place.path.ends_with('/') {
            items.push(Item::new("download", t("Download")));
        }
        if inside.is_some() {
            items.push(Item::new("copy-relative", t("Copy relative path")));
        }
        items.push(Item::new("copy-full", t("Copy full path")));
        (items, turn)
    }

    /// `resolveOpenInDiff`: the newest turn that changed the file. A bare name counts when one
    /// changed file ends with it, and a turn that lists only some of its files settles nothing.
    fn turn_of(&self, path: &str, cx: &Context<Self>) -> Option<(String, String)> {
        let session = self.session.read(cx);
        let model = session.thread.read(cx);
        let Selection::Thread(thread) = &session.selection else {
            return None;
        };
        let detail = model.detail.as_ref()?;
        if model.thread_id.as_ref() != Some(thread) {
            return None;
        }
        let mut turns: Vec<&Value> = detail
            .checkpoints
            .iter()
            .filter(|turn| turn["status"] != "stale")
            .collect();
        turns.sort_by_key(|turn| std::cmp::Reverse(turn["appRunOrdinal"].as_i64()));
        for turn in turns {
            let changed = changed_files(turn);
            let found: Vec<&String> = if changed.iter().any(|file| file == path) {
                changed.iter().filter(|file| *file == path).collect()
            } else if path.contains(['/', '\\']) {
                Vec::new()
            } else {
                let suffix = format!("/{path}");
                (changed.iter())
                    .filter(|file| file.ends_with(&suffix))
                    .collect()
            };
            let partial = turn["filesTotal"].is_number()
                || (turn["repositories"].as_array().into_iter().flatten())
                    .any(|repository| repository["filesTotal"].is_number());
            if let [only] = found.as_slice()
                && (*only == path || !partial)
            {
                return Some((turn["runId"].as_str()?.to_owned(), (*only).clone()));
            }
            if !found.is_empty() || partial {
                return None;
            }
        }
        None
    }

    fn page_items(&self, url: &str, cx: &Context<Self>) -> Vec<Item> {
        let session = self.session.read(cx);
        let mut items = Vec::new();
        if let Selection::Thread(thread) = &session.selection
            && let Some(thread) = session.shell.threads.get(thread)
            && let Some(reference) = PrRef::from_url(&thread.project_id, url)
            && session.may("orchestration:operate")
        {
            let links = thread.extra.get("pullRequests").and_then(Value::as_array);
            let linked = (links.into_iter().flatten())
                .filter(|link| link["source"] != "stack-dismissed")
                .any(|link| {
                    link["number"] == reference.number
                        && same(&link["repository"], &reference.repository)
                        && same(&link["host"], reference.host.as_deref().unwrap_or_default())
                });
            items.push(if linked {
                Item::new("unlink-from-thread", t("Unlink from thread"))
            } else {
                Item::new("link-to-thread", t("Link to thread"))
            });
        }
        items.push(Item::new("open-external", t("Open in system browser")));
        items.push(Item::new("copy-link", t("Copy Link")));
        items
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Shown> {
        let shown = self.shown.take()?;
        if self.focus.is_focused(window)
            && let Some(restore) = &shown.restore
        {
            window.focus(restore, cx);
        }
        cx.notify();
        Some(shown)
    }

    fn pick(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.close(window, cx) else {
            return;
        };
        match shown.target {
            Target::Page(url) => self.pick_page(id, url, cx),
            Target::File(target) if id == "open-in-diff" => {
                if let Some((run, path)) = shown.turn {
                    cx.emit(Request::TurnFile { run, path });
                } else {
                    file_link::open(&target, cx);
                }
            }
            Target::File(target) => self.pick_file(id, &target, cx),
        }
    }

    fn pick_page(&self, id: &str, url: String, cx: &mut Context<Self>) {
        match id {
            "open-external" => cx.open_url(&url),
            "copy-link" => cx.write_to_clipboard(ClipboardItem::new_string(url)),
            _ => self.session.update(cx, |session, cx| {
                let Selection::Thread(thread) = session.selection.clone() else {
                    return;
                };
                let project = (session.shell.threads.get(&thread)).map(|of| of.project_id.clone());
                let Some(found) = project.and_then(|project| PrRef::from_url(&project, &url))
                else {
                    return;
                };
                let mut fields = json!({
                    "host": found.host,
                    "repository": found.repository,
                    "number": found.number,
                });
                let (kind, title) = if id == "link-to-thread" {
                    fields["url"] = json!(url);
                    fields["source"] = json!("manual");
                    ("thread.pull-request.link", t("Unable to link pull request"))
                } else {
                    (
                        "thread.pull-request.unlink",
                        t("Unable to unlink pull request"),
                    )
                };
                session.thread_command(kind, &thread, fields, cx, move |_, error, cx| {
                    if let Some(error) = error {
                        crate::pr_detail::toast_error(title, error, cx);
                    }
                });
            }),
        }
    }

    fn pick_file(&self, id: &str, target: &str, cx: &mut Context<Self>) {
        let root = self.session.read(cx).workspace_folder().unwrap_or_default();
        let place = file_link::Place::of(target, &root);
        if id == "preview-media" {
            if let Some(source) = crate::chat_images::source_of(&place.path, cx) {
                let all = vec![(source.clone(), place.name().to_owned())];
                crate::pictures::open(all, &source, cx);
            }
            return;
        }
        if id == "copy-relative" || id == "copy-full" {
            let relative = id == "copy-relative";
            file_link::locate(target, cx, move |found, cx| {
                let text = match found.inside(&root) {
                    Some(inside) if relative => found.at(inside),
                    _ => found.at(&found.path),
                };
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            });
            return;
        }
        let (id, menu) = (id.to_owned(), cx.entity());
        file_link::locate(target, cx, move |found, cx| {
            menu.update(cx, |menu, cx| match id.as_str() {
                "open" => file_link::edit(&menu.session, &found, cx),
                "reveal" => {
                    let payload =
                        json!({"cwd": found.path, "editor": "file-manager", "reveal": true});
                    menu.session.update(cx, |session, cx| {
                        session.open_on_host(payload, t("Unable to reveal file"), cx);
                    });
                }
                _ => cx.emit(Request::Download(found.path.clone())),
            });
        });
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.shown.as_mut() else {
            return;
        };
        cx.stop_propagation();
        match shown.menu.key(&event.keystroke.key) {
            KeyOutcome::Pick(id) => self.pick(&id, window, cx),
            KeyOutcome::Dismiss => {
                self.close(window, cx);
            }
            KeyOutcome::Moved => cx.notify(),
            KeyOutcome::Ignored => {}
        }
    }
}

/// The paths a turn changed, those of its other repositories under their folder.
fn changed_files(turn: &Value) -> Vec<String> {
    let names = |files: &Value| -> Vec<String> {
        (files.as_array().into_iter().flatten())
            .filter_map(|file| file["path"].as_str().map(str::to_owned))
            .collect()
    };
    let mut changed = names(&turn["files"]);
    for repository in turn["repositories"].as_array().into_iter().flatten() {
        let Some(folder) = repository["relativePath"].as_str() else {
            continue;
        };
        if !folder.starts_with("../") {
            let inner = names(&repository["files"]).into_iter();
            changed.extend(inner.map(|file| match folder {
                "" | "." => file,
                folder => format!("{folder}/{file}"),
            }));
        }
    }
    changed.sort();
    changed.dedup();
    changed
}

fn same(value: &Value, text: &str) -> bool {
    value
        .as_str()
        .is_some_and(|value| value.eq_ignore_ascii_case(text))
}

impl Render for LinkMenu {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key));
        let Some(shown) = &self.shown else {
            return root;
        };
        let (pick, hover, dismiss) = (cx.entity(), cx.entity(), cx.entity());
        root.child(context_menu::render(
            &shown.menu,
            theme(cx),
            move |id, window, cx| pick.update(cx, |this, cx| this.pick(id, window, cx)),
            move |target, _, cx| {
                hover.update(cx, |this, cx| {
                    if let Some(shown) = this.shown.as_mut()
                        && shown.menu.hover(target)
                    {
                        cx.notify();
                    }
                });
            },
            move |window, cx| {
                dismiss.update(cx, |this, cx| {
                    this.close(window, cx);
                });
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn a_turn_lists_the_files_of_its_repositories_by_folder() {
        let turn = json!({
            "files": [{"path": "src/a.rs"}],
            "repositories": [
                {"relativePath": "lib", "files": [{"path": "b.rs"}]},
                {"relativePath": ".", "files": [{"path": "src/a.rs"}]},
                {"relativePath": "../else", "files": [{"path": "c.rs"}]},
                {"files": [{"path": "d.rs"}]},
            ],
        });
        assert_eq!(super::changed_files(&turn), ["lib/b.rs", "src/a.rs"]);
    }
}
