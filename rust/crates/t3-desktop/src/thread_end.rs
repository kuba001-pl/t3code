//! What a thread is doing now and next, under its last row (`ThreadNow.tsx`,
//! `QueuedRunsControl.tsx`).

use std::collections::HashSet;

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Task, Window, div,
};
use serde_json::{Value, json};
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::shell::ThreadShell;
use t3_client::t3_protocol::thread::{TurnItem, TurnItemBody};

use crate::force_stop;
use crate::i18n::t;
use crate::prefs::dp;
use crate::sent_message::{Origin, Sender};
use crate::session::queue::{self, Queue, Queued};
use crate::session::{Session, ThreadModel};
use crate::settings::widgets::{ghost_button, ghost_muted_button, kbd};
use crate::subagents::{Intent, logic::display_title};
use crate::theme::{Theme, radius_2xl};
use crate::thread_view::content_lane;
use crate::time;
use crate::ui::{Tipped, icon, link};
use crate::work_log::command;

/// `QUEUE_VISIBLE_ROWS`.
const VISIBLE: usize = 3;
/// `BACKGROUND_WORK_STOP_RETRY_AFTER_MS`.
const STOP_RETRY_AFTER_MS: i64 = 10_000;
const GROUP: &str = "queued-message";

/// What the end of the open thread remembers.
#[derive(Default)]
pub struct State {
    show_all: bool,
    /// The queued run a command is on its way for.
    busy: Option<String>,
    /// The queued run the composer edits.
    pub editing: Option<String>,
    /// The background tasks asked to stop, and until when.
    stopping: Option<(Vec<String>, i64)>,
    retry: Option<Task<()>>,
}

/// The pencil of a queued message.
pub struct EditQueued(pub String);

impl EventEmitter<EditQueued> for Session {}

/// "Details" of the background work line.
pub struct ShowBackgroundWork;

impl EventEmitter<ShowBackgroundWork> for Session {}

/// The seconds since `since`, counted only while drawn.
pub struct Elapsed {
    since: i64,
    _tick: Task<()>,
}

impl Elapsed {
    fn new(since: i64, cx: &mut Context<Self>) -> Self {
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(time::until_next(1_000))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self { since, _tick: tick }
    }
}

impl Render for Elapsed {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let elapsed = (time::now_ms() - self.since).max(1_000);
        crate::prefs::tabular(div())
            .flex_none()
            .child(time::format_duration(elapsed as f64 / 1_000.))
    }
}

struct Line {
    glyph: &'static str,
    ink: Option<gpui_kit::Hsla>,
    title: AnyElement,
    description: Option<AnyElement>,
    /// When the work started, for the time beside the actions.
    since: Option<i64>,
    actions: Vec<AnyElement>,
}

impl Line {
    fn draw(
        self,
        id: &'static str,
        theme: &Theme,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let muted = theme.muted_foreground;
        let faint = muted.opacity(if theme.is_dark() { 0.6 } else { 0.8 });
        let elapsed = self.since.map(|since| {
            let key = SharedString::from(format!("{id}-{since}"));
            window
                .use_keyed_state(key, cx, |_, cx| Elapsed::new(since, cx))
                .into_any_element()
        });
        let actions: Vec<_> = elapsed.into_iter().chain(self.actions).collect();
        content_lane(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .px_1()
                .pb_2()
                .text_xs()
                .line_height(dp(16.))
                .text_color(muted)
                .child(icon(self.glyph, dp(14.), self.ink.unwrap_or(muted)))
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .gap(dp(5.))
                        .overflow_hidden()
                        .child(div().flex_none().max_w_full().truncate().child(self.title))
                        .children(self.description.map(|description| {
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(faint)
                                .child(description)
                        })),
                )
                .when(!actions.is_empty(), |line| {
                    line.child(
                        div()
                            .flex()
                            .flex_none()
                            .ml_1p5()
                            .gap(dp(10.))
                            .children(actions),
                    )
                }),
        )
        .into_any_element()
    }
}

/// `ThreadNow`: what needs you, the work going on and the goal.
#[derive(Default)]
pub struct Now([Option<Line>; 3]);

impl Now {
    pub fn draw(self, theme: &Theme, window: &mut Window, cx: &mut App) -> Vec<AnyElement> {
        let ids = ["thread-attention", "thread-work", "thread-goal"];
        let lines = ids.into_iter().zip(self.0);
        lines
            .filter_map(|(id, line)| Some(line?.draw(id, theme, window, cx)))
            .collect()
    }
}

type OnClick = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// Everything the thread shows under its last row, or nothing.
pub struct End<'a> {
    pub detail: &'a ThreadDetail,
    pub model: &'a Entity<ThreadModel>,
    pub session: &'a Entity<Session>,
    pub theme: &'a Theme,
}

impl End<'_> {
    pub fn now(&self, cx: &App) -> Now {
        let session = self.session.read(cx);
        let Some(shell) = session.shell.threads.get(&self.detail.thread.id).cloned() else {
            return Now::default();
        };
        let tasks = background_tasks(&shell);
        let stop =
            queue::run_stop(self.detail).filter(|stop| !stop.background || !tasks.is_empty());
        let unresponsive = stop.as_ref().map(|stop| stop.unresponsive);
        let stop = stop.map(|stop| self.stop_line(&stop, cx));
        let (attention, work) = match unresponsive {
            Some(true) => (stop, self.background_line(tasks, cx)),
            Some(false) => (self.child_input_line(&shell, cx), stop),
            None => (
                self.child_input_line(&shell, cx),
                self.background_line(tasks, cx),
            ),
        };
        let goal = self.goal_line(&shell, cx);
        Now([attention, work, goal])
    }

    fn may_operate(&self, cx: &App) -> bool {
        self.session.read(cx).can_send()
    }

    /// `runStopNowItem`.
    fn stop_line(&self, stop: &queue::RunStop, cx: &App) -> Line {
        let theme = self.theme;
        let session = self.session.read(cx);
        let machine = session.machine_of_thread(&self.detail.thread.id);
        let force = stop.unresponsive && machine.supports("threadForceStop") && session.can_send();
        let action = force.then(|| {
            let busy = force_stop::is_stopping(&self.detail.thread.id, cx);
            let label = if busy {
                t("Force stopping...")
            } else {
                t("Force stop")
            };
            let (session, server) = (self.session.clone(), machine.key);
            let (thread, run) = (self.detail.thread.id.clone(), stop.run.clone());
            link("force-stop", label, false, theme)
                .when(busy, |link| link.opacity(0.64))
                .on_click(move |_, _, cx| {
                    force_stop::force_stop(&session, server, thread.clone(), Some(&run), cx);
                })
                .into_any_element()
        });
        let title = if stop.unresponsive {
            t("Agent not responding to Stop")
        } else {
            t("Stopping")
        };
        Line {
            glyph: if stop.unresponsive {
                "triangle-alert"
            } else {
                "circle-stop"
            },
            ink: stop.unresponsive.then_some(theme.warning_foreground),
            title: title.into_any_element(),
            description: stop.unresponsive.then(|| {
                t("It may be short on memory. Force stop kills its processes.").into_any_element()
            }),
            since: stop.requested_at,
            actions: action.into_iter().collect(),
        }
    }

    /// `backgroundWorkNowItem`.
    fn background_line(&self, tasks: Vec<Value>, cx: &App) -> Option<Line> {
        let work = Background::of(&tasks)?;
        let theme = self.theme;
        let only = (work.items.len() == 1).then(|| &work.items[0]);
        let item = only.and_then(|only| {
            let id = tasks[only.task]["nativeItemId"]
                .as_str()
                .unwrap_or(&only.id);
            item_of(self.detail, id)
        });
        let since = item
            .and_then(|item| item.base.started_at.as_ref())
            .and_then(|at| time::parse_iso_ms(at));
        // What the subagent that moved last is at.
        let newest = (work.items.iter())
            .filter_map(|entry| {
                let id = tasks[entry.task]["nativeItemId"]
                    .as_str()
                    .unwrap_or(&entry.id);
                let item = item_of(self.detail, id)?;
                let TurnItemBody::Other(fields) = &item.body else {
                    return None;
                };
                let progress = fields.get("progress")?.as_str()?;
                let progress = progress.split_whitespace().collect::<Vec<_>>().join(" ");
                (!progress.is_empty()).then(|| (item.base.updated_at.clone(), entry, progress))
            })
            .max_by(|a, b| a.0.cmp(&b.0));
        let description = match (only, newest) {
            (Some(_), newest) => newest.map(|(_, _, progress)| progress),
            (None, Some((_, entry, progress))) => Some(format!("{}: {progress}", entry.label)),
            (None, None) => Some(work.labels().join(", ")),
        };
        let ids: Vec<String> = work.items.iter().map(|item| item.id.clone()).collect();
        let stopping = (self.model.read(cx).end.stopping.as_ref())
            .is_some_and(|(tasks, until)| *tasks == ids && *until > time::now_ms());
        let locked = stopping || self.detail.activity_run().is_some() || !self.may_operate(cx);
        let details = {
            let session = self.session.clone();
            link("background-details", t("Details"), false, theme).on_click(move |_, _, cx| {
                session.update(cx, |_, cx| cx.emit(ShowBackgroundWork));
            })
        };
        let stop = {
            let (session, model) = (self.session.clone(), self.model.clone());
            let label = if stopping {
                t("Stopping...")
            } else {
                crate::i18n::meaning(0x4bf9_3278_18b5_8241, "Stop")
            };
            link("background-stop", label, false, theme)
                .when(locked, |link| link.opacity(0.64))
                .when(!locked, |link| {
                    link.on_click(move |_, _, cx| {
                        model.update(cx, |model, cx| model.end.stop(ids.clone(), cx));
                        session.update(cx, Session::stop_background);
                    })
                })
        };
        let commands = work.items.iter().all(|item| item.kind != "subagent");
        Some(Line {
            glyph: if commands {
                "terminal"
            } else {
                "circle-dashed"
            },
            ink: None,
            title: work.title.clone().into_any_element(),
            description: description.map(IntoElement::into_any_element),
            since: only.and(since),
            actions: vec![details.into_any_element(), stop.into_any_element()],
        })
    }

    /// `childInputNowItem`.
    fn child_input_line(&self, shell: &ThreadShell, cx: &App) -> Option<Line> {
        if shell.pending_runtime_request.is_some() {
            return None;
        }
        let session = self.session.read(cx);
        let environment = json!(session.environment_id());
        let children =
            crate::approval::children(&session.shell, &environment, &shell.id, |thread| {
                thread.pending_runtime_request.is_some()
            });
        let first = *children.first()?;
        let approval = |child: &ThreadShell| {
            let request = child.pending_runtime_request.as_ref();
            request.is_some_and(|request| crate::approval::is_approval(&request.kind))
        };
        let open = |id: SharedString, label: &str, muted: bool, thread: &ThreadShell| {
            let (session, thread) = (self.session.clone(), thread.id.clone());
            link(id, label, muted, self.theme).on_click(
                move |event: &ClickEvent, _, cx: &mut App| {
                    let intent = Intent::of(event, cx);
                    session.update(cx, |session, cx| {
                        session.open_beside(thread.clone(), intent, cx);
                    });
                },
            )
        };
        let names = children.iter().enumerate().map(|(index, child)| {
            let comma = (index + 1 < children.len()).then_some(",");
            div()
                .flex()
                .child(open(
                    format!("child-{}", child.id).into(),
                    &child.title,
                    true,
                    child,
                ))
                .children(comma)
        });
        let action = if approval(first) {
            t("Open approval")
        } else {
            t("Open question")
        };
        Some(Line {
            glyph: if approval(first) {
                "shield-question-mark"
            } else {
                "message-circle"
            },
            ink: Some(self.theme.info_foreground),
            title: children_title(&children, approval).into_any_element(),
            description: Some(div().flex().gap_1().children(names).into_any_element()),
            since: None,
            actions: vec![open("child-open".into(), action, false, first).into_any_element()],
        })
    }

    /// `goalNowItem`.
    fn goal_line(&self, shell: &ThreadShell, cx: &App) -> Option<Line> {
        let goal = shell.extra.get("goal").filter(|goal| goal.is_object())?;
        let session = self.session.read(cx);
        let working = self.detail.activity_run().is_some();
        let instance = &self.detail.thread.provider_instance_id;
        let driver = (session.providers.iter())
            .find(|provider| provider.instance_id == *instance)
            .map_or("", |provider| provider.driver.as_str());
        let status = goal["status"].as_str().unwrap_or_default();
        let can_clear = driver != "antigravity" && session.can_send();
        let can_resume = can_clear
            && driver != "claudeAgent"
            && !working
            && !matches!(status, "active" | "complete");
        let send = |id: &'static str, label, muted, text: &'static str| {
            let session = self.session.clone();
            link(id, label, muted, self.theme).on_click(move |_, _, cx| {
                session.update(cx, |session, cx| {
                    session.send_command(text, cx);
                });
            })
        };
        let mut actions = Vec::new();
        if can_resume {
            let resume = send("goal-resume", t("Resume"), false, "/goal resume");
            actions.push(resume.into_any_element());
            actions.push("·".into_any_element());
        }
        if can_clear {
            let clear = send(
                "goal-clear",
                crate::i18n::meaning(0x4263_54e3_2729_bb5a, "Clear"),
                true,
                "/goal clear",
            );
            actions.push(clear.into_any_element());
        }
        let objective = goal["objective"].as_str().unwrap_or_default().to_owned();
        let line: Vec<&str> = objective.split_whitespace().collect();
        Some(Line {
            glyph: "target",
            ink: None,
            title: div()
                .id("goal-title")
                .font_weight(FontWeight::MEDIUM)
                .text_color(self.theme.foreground)
                .child(goal_title(goal, working))
                .tip(objective.clone())
                .into_any_element(),
            description: Some(line.join(" ").into_any_element()),
            since: None,
            actions,
        })
    }

    /// `QueuedRunsControl`.
    pub fn queue(&self, cx: &App) -> Option<AnyElement> {
        let queue = Queue::of(self.detail);
        let count = queue.runs.len();
        if count == 0 {
            return None;
        }
        let state = &self.model.read(cx).end;
        let folds = count > VISIBLE;
        let shown = if folds && !state.show_all {
            VISIBLE - 1
        } else {
            count
        };
        // Nothing goes out while the thread's folder is missing.
        let here = self.session.read(cx).missing_folder().is_none();
        let rows = (0..shown).map(|index| self.queued(&queue, index, (shown, here), cx));
        let theme = self.theme;
        let toggle = folds.then(|| {
            let (label, glyph) = if state.show_all {
                (t("Show fewer").to_owned(), "chevron-up")
            } else {
                (tr!("Show all {count} queued", count), "chevron-down")
            };
            let model = self.model.clone();
            div().flex().justify_end().pr_1().child(
                link("show-queue", &label, true, theme)
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_xs()
                    .line_height(dp(16.))
                    .child(icon(glyph, dp(14.), theme.muted_foreground))
                    .on_click(move |_, _, cx| {
                        model.update(cx, |model, cx| {
                            model.end.show_all = !model.end.show_all;
                            model.resized_end();
                            cx.notify();
                        });
                    }),
            )
        });
        Some(
            content_lane(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .pb_4()
                    .child(div().flex().flex_col().items_end().gap_3().children(rows))
                    .children(toggle),
            )
            .into_any_element(),
        )
    }

    fn queued(
        &self,
        queue: &Queue,
        index: usize,
        (shown, here): (usize, bool),
        cx: &App,
    ) -> AnyElement {
        let theme = self.theme;
        let queued = &queue.runs[index];
        let run = &queued.run.id;
        let state = &self.model.read(cx).end;
        let editing = state.editing.as_ref() == Some(run);
        let busy = state.busy.is_some();
        let muted = theme.muted_foreground;
        let text = crate::chips::plain_text(queued.text(), false);
        let text = (text != crate::attachments::BOOTSTRAP_PROMPT)
            .then(|| SharedString::from(text.trim().to_owned()))
            .filter(|text| !text.is_empty());
        let attachments = queued
            .message
            .map_or(&[][..], |message| &message.attachments);
        let images = crate::sent_attachments::SentAttachments::new(attachments).thumbnails(theme);
        let edge = if editing {
            theme.primary.opacity(0.6)
        } else if queued.guest().is_some() {
            crate::guest_share::line(theme).opacity(0.5)
        } else {
            muted.opacity(0.4)
        };
        let guest = queued.guest().map(|guest| {
            crate::guest_share::message_name(guest["name"].as_str().unwrap_or(t("Guest")), theme)
        });
        let origin = queued.message.map(Origin::queued);
        let from = origin.map_or(Sender::You, |origin| origin.sender());
        let folds = matches!(from, Sender::Agent | Sender::Automation);
        let fold = format!("queued-sender:{run}");
        let open = !folds || self.model.read(cx).expanded.contains(&fold);
        let header = origin.filter(|_| folds).map(|origin| {
            let session = self.session.read(cx);
            origin.header(fold, self.model, session, theme, cx)
        });
        let body = div()
            .id(key("queued-body", run))
            .flex()
            .flex_col()
            .gap_2()
            .when(folds, |body| {
                body.max_h(dp(384.)).overflow_y_scroll().px_3().pb_2()
            })
            .children(images)
            .children(text);
        let bubble = div()
            .flex()
            .flex_col()
            .min_w_0()
            .max_w(gpui_kit::relative(0.8))
            .when(folds && open, Styled::w_full)
            .rounded(radius_2xl())
            .border_1()
            .border_dashed()
            .border_color(edge)
            .when(!folds, |bubble| bubble.px_3().py_2())
            .text_sm()
            .line_height(dp(20.))
            .text_color(if editing { theme.foreground } else { muted })
            .children(header)
            .when(open, |bubble| bubble.child(body));
        let sent = queued.message.map(|message| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .mr_1()
                .px_1()
                .invisible()
                .group_hover(GROUP, Styled::visible)
                .children(origin.and_then(|origin| origin.link(self.session, theme, cx)))
                .child(crate::message_footer::sent_at(&message.created_at, theme))
        });
        let mut controls = div()
            .flex()
            .items_center()
            .gap(dp(2.))
            .pr_1()
            .text_xs()
            .line_height(dp(16.))
            .text_color(muted)
            .children(sent);
        if self.may_operate(cx) {
            if editing {
                let session = self.session.clone();
                controls = controls
                    .child(
                        div()
                            .px_1()
                            .text_color(theme.foreground)
                            .child(t("Editing in the composer")),
                    )
                    .child(
                        ghost_button(
                            "cancel-queued-edit",
                            None,
                            Some(t("Cancel").into()),
                            24.,
                            theme,
                        )
                        .on_click(move |_, _, cx| {
                            session.update(cx, |_, cx| cx.emit(EditQueued(String::new())));
                        }),
                    );
            } else {
                let last = shown < queue.runs.len() && index + 1 == shown;
                controls = controls
                    .children((queue.runs.len() > 1).then(|| self.moves(queue, index, last, busy)))
                    .children(
                        (queue.can_send(queued) && here)
                            .then(|| self.send_now(queue, index, busy, cx)),
                    )
                    .child(self.edit(queue, queued, index, busy, cx))
                    .child(self.remove(run, busy));
            }
        }
        div()
            .group(GROUP)
            .flex()
            .flex_col()
            .items_end()
            .w_full()
            .gap_1()
            .when(from == Sender::App, |column| {
                column.child(crate::sent_message::app_line(theme))
            })
            .children(guest)
            .child(bubble)
            .child(controls)
            .into_any_element()
    }

    /// Runs `command` for a queued run, one at a time.
    fn act(
        &self,
        run: &str,
        command: impl Fn(&mut Session, &str, Done, &mut Context<Session>) + 'static,
    ) -> OnClick {
        let (session, model, run) = (self.session.clone(), self.model.clone(), run.to_owned());
        Box::new(move |_, _, cx| {
            if model.read(cx).end.busy.is_some() {
                return;
            }
            model.update(cx, |model, cx| {
                model.end.busy = Some(run.clone());
                cx.notify();
            });
            let done = Done(model.clone());
            session.update(cx, |session, cx| command(session, &run, done, cx));
        })
    }

    /// `queuedRunMoves`, as buttons.
    fn moves(&self, queue: &Queue, index: usize, last: bool, busy: bool) -> Div {
        let run = &queue.runs[index].run.id;
        let thread = &self.detail.thread.id;
        let [up, down] = queue.moves(index);
        let button = |id: &'static str, glyph, label: &'static str, before| {
            let before: Option<Option<String>> = before;
            let button = ghost_muted_button(key(id, run), Some(glyph), None, 24., self.theme);
            match before.filter(|_| !busy) {
                None => button.opacity(0.64).cursor_default(),
                Some(before) => {
                    let (thread, model) = (thread.clone(), self.model.clone());
                    let expand = last && id == "queue-down";
                    let act = self.act(run, move |session, run, done, cx| {
                        let fields = json!({ "runId": run, "beforeRunId": before });
                        session.queue_command(
                            "queued-run.reorder",
                            &thread,
                            fields,
                            None,
                            cx,
                            |cx| {
                                done.run(cx);
                            },
                        );
                    });
                    button.tip(label).on_click(move |event, window, cx| {
                        if expand {
                            model.update(cx, |model, _| model.end.show_all = true);
                        }
                        act(event, window, cx);
                    })
                }
            }
        };
        div()
            .flex()
            .invisible()
            .group_hover(GROUP, Styled::visible)
            .child(button(
                "queue-up",
                "chevron-up",
                crate::i18n::meaning(0xd01c_bbcb_bb35_45c6, "Move up"),
                up,
            ))
            .child(button("queue-down", "chevron-down", t("Move down"), down))
    }

    fn send_now(&self, queue: &Queue, index: usize, busy: bool, cx: &App) -> AnyElement {
        let queued = &queue.runs[index];
        let tip = if queue.idle {
            t("Start a turn with this message")
        } else if queue.skips_compaction {
            t("Skip compaction and send this message")
        } else if queued.moves_first() {
            t("Move this command to the front of the queue")
        } else {
            t("Send into the current turn")
        };
        let shortcut = (index == 0)
            .then(|| crate::keybindings::steer_queued_shortcut(cx))
            .flatten();
        let keys = shortcut.as_deref().map(|spec| {
            let keys = crate::keybindings::key_parts(spec).into_iter();
            let keys = keys.map(|key| {
                if key == "Enter" {
                    "\u{21b5}".into()
                } else {
                    key
                }
            });
            div()
                .flex()
                .gap_1()
                .children(keys.map(|key| kbd(key, self.theme)))
        });
        let tip = match shortcut {
            Some(spec) => format!("{tip} ({})", crate::keybindings::label(&spec)),
            None => tip.to_owned(),
        };
        let run = &queued.run.id;
        let id = key("queue-send", run);
        ghost_muted_button(
            id,
            Some("arrow-up"),
            Some(t("Send now").into()),
            24.,
            self.theme,
        )
        .children(keys)
        .tip(tip)
        .when(busy, |button| button.opacity(0.64))
        .on_click(self.act(run, |session, run, done, cx| {
            session.send_queued(run, cx, |cx| done.run(cx));
        }))
        .into_any_element()
    }

    /// A guest's message keeps the guest's words, and an open question holds the composer.
    fn edit(
        &self,
        queue: &Queue,
        queued: &Queued,
        index: usize,
        busy: bool,
        cx: &App,
    ) -> AnyElement {
        let asked = self.detail.pending_question().is_some();
        let tip = if asked {
            t("Answer the question to edit queued messages")
        } else if index + 1 == queue.runs.len() {
            crate::i18n::once(tr!(
                "Edit in the composer ({shortcut})",
                shortcut = "Alt+Up"
            ))
        } else {
            t("Edit in the composer")
        };
        let run = queued.run.id.clone();
        let blocked = asked || busy || queued.guest().is_some() || queued.message.is_none();
        let session = self.session.clone();
        let editing = self.model.read(cx).end.editing.is_some();
        ghost_muted_button(
            key("queue-edit", &run),
            Some("pencil"),
            None,
            24.,
            self.theme,
        )
        .tip(tip)
        .when(blocked, |button| button.opacity(0.64).cursor_default())
        .when(!blocked, |button| {
            button.on_click(move |_, _, cx| {
                session.update(cx, |_, cx| {
                    if editing {
                        cx.emit(EditQueued(String::new()));
                    }
                    cx.emit(EditQueued(run.clone()));
                });
            })
        })
        .into_any_element()
    }

    fn remove(&self, run: &str, busy: bool) -> AnyElement {
        let thread = self.detail.thread.id.clone();
        ghost_muted_button(key("queue-remove", run), Some("x"), None, 24., self.theme)
            .tip(t("Remove from queue"))
            .when(busy, |button| button.opacity(0.64))
            .on_click(self.act(run, move |session, run, done, cx| {
                let fields = json!({ "runId": run });
                session.queue_command("queued-run.cancel", &thread, fields, None, cx, |cx| {
                    done.run(cx);
                });
            }))
            .into_any_element()
    }
}

fn key(name: &str, run: &str) -> SharedString {
    format!("{name}-{run}").into()
}

/// Ends the busy state [`End::act`] began.
struct Done(Entity<ThreadModel>);

impl Done {
    fn run(self, cx: &mut Context<Session>) {
        self.0.update(cx, |model, cx| {
            model.end.busy = None;
            cx.notify();
        });
    }
}

impl State {
    /// Stop stays "Stopping..." for a while, then can be pressed again.
    fn stop(&mut self, tasks: Vec<String>, cx: &mut Context<ThreadModel>) {
        self.stopping = Some((tasks, time::now_ms() + STOP_RETRY_AFTER_MS));
        self.retry = Some(cx.spawn(async move |this, cx| {
            let wait = std::time::Duration::from_millis(STOP_RETRY_AFTER_MS.unsigned_abs());
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |model: &mut ThreadModel, cx| {
                model.end.stopping = None;
                cx.notify();
            });
        }));
        cx.notify();
    }
}

fn item_of<'a>(detail: &'a ThreadDetail, native: &str) -> Option<&'a TurnItem> {
    detail.items.iter().rfind(|item| {
        let id = (item.base.native_item_ref.as_ref())
            .and_then(|native| native["nativeId"].as_str())
            .filter(|id| !id.is_empty());
        id.unwrap_or(&item.base.id) == native
    })
}

pub fn background_tasks(shell: &ThreadShell) -> Vec<Value> {
    let tasks = shell.extra.get("pendingBackgroundTasks");
    tasks.and_then(Value::as_array).cloned().unwrap_or_default()
}

/// `backgroundWorkHoldsCompletion`.
fn holds(task: &Value) -> bool {
    task["awaited"] == true || matches!(kind(task), "subagent" | "background_task")
}

fn kind(task: &Value) -> &str {
    task["kind"].as_str().unwrap_or("background_task")
}

fn noun(kind: &str) -> &'static str {
    match kind {
        "subagent" => "subagent",
        "command" => "command",
        "monitor" => "monitor",
        _ => "background task",
    }
}

fn counted(kind: &str, count: usize) -> String {
    match kind {
        "subagent" => tr!("{count} subagents", count),
        "command" => tr!("{count} commands", count),
        "monitor" => tr!("{count} monitors", count),
        _ => tr!("{count} background tasks", count),
    }
}

/// `singleKindTitle`.
fn single(kind: &str, waits: bool) -> &'static str {
    match (kind, waits) {
        ("subagent", true) => t("Waiting on a subagent"),
        ("subagent", false) => t("Running a subagent"),
        ("command", true) => t("Waiting on a command"),
        ("command", false) => t("Running a command"),
        ("monitor", true) => t("Waiting on a monitor"),
        ("monitor", false) => t("Running a monitor"),
        (_, true) => t("Waiting on a background task"),
        (_, false) => t("Running a background task"),
    }
}

struct Entry {
    /// Its place in the shell's list.
    task: usize,
    id: String,
    kind: String,
    label: String,
}

/// `presentPendingBackgroundWork`.
struct Background {
    title: String,
    items: Vec<Entry>,
}

impl Background {
    fn of(tasks: &[Value]) -> Option<Self> {
        let waits = tasks.iter().any(holds);
        let on = |what: String| {
            if waits {
                tr!("Waiting on {groups}", groups = what)
            } else {
                tr!("Running {groups}", groups = what)
            }
        };
        let mut items: Vec<Entry> = tasks
            .iter()
            .enumerate()
            .map(|(at, task)| {
                let kind = kind(task);
                let described = task["description"].as_str().unwrap_or_default().trim();
                let label = match kind {
                    "subagent" => display_title(described).trim().to_owned(),
                    "command" | "monitor" => command::display(described),
                    _ => described.to_owned(),
                };
                Entry {
                    task: at,
                    id: task["taskId"].as_str().unwrap_or_default().to_owned(),
                    label: if label.is_empty() {
                        t(noun(kind)).to_owned()
                    } else {
                        label
                    },
                    kind: kind.to_owned(),
                }
            })
            .collect();
        let order = ["subagent", "command", "monitor", "background_task"];
        items.sort_by_key(|item| order.iter().position(|kind| *kind == item.kind));
        let title = match &items[..] {
            [] => return None,
            [only] if only.label != t(noun(&only.kind)) => {
                if waits {
                    tr!("Waiting · {label}", label = only.label)
                } else {
                    tr!("Running · {label}", label = only.label)
                }
            }
            [only] => single(&only.kind, waits).to_owned(),
            _ => {
                let groups = order.iter().filter_map(|kind| {
                    let count = items.iter().filter(|item| item.kind == *kind).count();
                    (count > 0).then(|| counted(kind, count))
                });
                on(join_with_and(&groups.collect::<Vec<_>>()))
            }
        };
        Some(Self { title, items })
    }

    /// `compactBackgroundWorkLabels`: several watched pull requests read as one.
    fn labels(&self) -> Vec<String> {
        const WATCH: &str = "pull-request-watch:";
        let watched = |entry: &&Entry| entry.kind == "monitor" && entry.id.starts_with(WATCH);
        let watches: Vec<&str> = (self.items.iter().filter(watched))
            .map(|entry| &entry.id[WATCH.len()..])
            .collect();
        if watches.len() < 2 {
            return self.items.iter().map(|item| item.label.clone()).collect();
        }
        let numbers: Vec<String> = (watches.iter())
            .filter_map(|watch| Some(format!("#{}", watch.rsplit_once('#')?.1)))
            .collect();
        let distinct = numbers.iter().collect::<HashSet<_>>().len() == watches.len();
        let names = if distinct {
            numbers
        } else {
            watches.iter().map(|watch| (*watch).to_owned()).collect()
        };
        let mut joined = Some(tr!(
            "Watching pull requests {references}",
            references = join_with_and(&names)
        ));
        (self.items.iter())
            .filter_map(|item| {
                if watched(&item) {
                    joined.take()
                } else {
                    Some(item.label.clone())
                }
            })
            .collect()
    }
}

fn join_with_and(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [items @ .., last] => tr!("{items} and {last}", items = items.join(", "), last),
    }
}

/// `childThreadInputsTitle`.
fn children_title(children: &[&ThreadShell], approval: impl Fn(&ThreadShell) -> bool) -> String {
    let count = children.len();
    let approvals = children.iter().filter(|child| approval(child)).count();
    let need = match approvals {
        0 => "input",
        all if all == count => "approval",
        _ => "you",
    };
    let side_chats = children.iter().filter(|child| child.is_side_chat()).count();
    let kind = match side_chats {
        0 => "subagent",
        all if all == count => "sideChat",
        _ => "thread",
    };
    if count == 1 {
        tr!("Subagent needs you", kind, need)
    } else {
        tr!("{count} threads need you", kind, need, count)
    }
}

/// `presentProviderGoal`.
fn goal_title(goal: &Value, working: bool) -> String {
    let tokens = |count: u64| match count {
        0..1_000 => count.to_string(),
        _ if (count + 500) / 1_000 < 1_000 => format!("{}k", (count + 500) / 1_000),
        _ => {
            let millions = format!("{:.1}", count as f64 / 1_000_000.);
            format!("{}m", millions.trim_end_matches(".0"))
        }
    };
    let mut parts = vec![
        match goal["status"].as_str().unwrap_or_default() {
            "active" if !working => t("Goal set"),
            "active" => t("Pursuing goal"),
            "paused" => t("Goal paused"),
            "blocked" => t("Goal blocked"),
            "usage_limited" => t("Goal hit a usage limit"),
            "budget_limited" => t("Goal reached its token budget"),
            _ => t("Goal complete"),
        }
        .to_owned(),
    ];
    if let Some(used) = goal["tokensUsed"].as_u64().filter(|used| *used > 0) {
        parts.push(match goal["tokenBudget"].as_u64() {
            Some(budget) => tr!(
                "{used} / {budget} tokens",
                used = tokens(used),
                budget = tokens(budget)
            ),
            None => tr!("{used} tokens", used = tokens(used)),
        });
    }
    if let Some(spent) = goal["timeUsedSeconds"]
        .as_f64()
        .filter(|spent| *spent >= 60.)
    {
        parts.push(time::format_duration(spent));
    }
    match goal["checks"].as_u64() {
        None | Some(0) => {}
        Some(checks) => parts.push(tr!("{count} checks", count = checks)),
    }
    parts.join(" \u{b7} ")
}

/// `BackgroundWorkDetails`: each task with its command, and the way to a subagent.
pub struct WorkDialog {
    session: Entity<Session>,
}

impl EventEmitter<crate::dialog::Dismissed> for WorkDialog {}

impl WorkDialog {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        Self { session }
    }

    fn task(
        &self,
        at: usize,
        task: &Value,
        detail: Option<&ThreadDetail>,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Div {
        let id = task["nativeItemId"].as_str().or(task["taskId"].as_str());
        let item = detail.zip(id).and_then(|(detail, id)| item_of(detail, id));
        let ran = item.and_then(|item| match &item.body {
            TurnItemBody::CommandExecution { input, .. } => Some(input.clone()),
            _ => None,
        });
        let ran = task["command"].as_str().map(str::to_owned).or(ran);
        let described = task["description"].as_str().unwrap_or_default().trim();
        let title = match &ran {
            Some(ran) if described.is_empty() || described == ran.trim() => t("Command").to_owned(),
            None if described.is_empty() => t(noun(kind(task))).to_owned(),
            _ => described.to_owned(),
        };
        let child = task["childThreadId"].as_str().map(|child| {
            let (session, child) = (self.session.clone(), child.to_owned());
            crate::ui::button(
                format!("open-task-{at}"),
                t("Open subagent"),
                crate::ui::ButtonKind::Outline,
                theme,
            )
            .on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                let intent = Intent::of(event, cx);
                session.update(cx, |session, cx| {
                    session.open_beside(child.clone(), intent, cx);
                });
                cx.emit(crate::dialog::Dismissed);
            }))
        });
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap_2()
            .text_sm()
            .line_height(dp(20.))
            .child(
                div()
                    .flex()
                    .w_full()
                    .justify_between()
                    .gap_3()
                    .child(div().min_w_0().font_weight(FontWeight::MEDIUM).child(title))
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .line_height(dp(20.))
                            .text_color(theme.muted_foreground)
                            .child(if holds(task) {
                                t("Waiting")
                            } else {
                                crate::i18n::meaning(0xd328_7679_a619_3a80, "Running")
                            }),
                    ),
            )
            .children(ran.map(|ran| {
                div()
                    .w_full()
                    .rounded(dp(6.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.2))
                    .p_3()
                    .font_family(crate::prefs::mono_font())
                    .text_xs()
                    .line_height(dp(16.))
                    .child(ran)
            }))
            .children(child)
    }
}

impl Render for WorkDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::ui::theme(cx).clone();
        let session = self.session.read(cx);
        let thread = session.thread.read(cx);
        let shell = (thread.thread_id.as_ref()).and_then(|id| session.shell.threads.get(id));
        let tasks = shell.map(background_tasks).unwrap_or_default();
        let sections: Vec<_> = (tasks.iter().enumerate())
            .map(|(at, task)| self.task(at, task, thread.detail.as_ref(), &theme, cx))
            .collect();
        let dialog = cx.entity().downgrade();
        crate::dialog::Frame {
            id: "background-work",
            width: 512.,
            title: t("Background work").into(),
            ..Default::default()
        }
        .render(
            div().flex().flex_col().gap_5().children(sections),
            div(),
            &theme,
            move |_, cx| {
                let _ = dialog.update(cx, |_, cx| cx.emit(crate::dialog::Dismissed));
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::Background;
    use serde_json::json;

    #[test]
    fn background_work_reads_as_one_line() {
        let title = |tasks: serde_json::Value| {
            let work = Background::of(tasks.as_array().unwrap()).unwrap();
            (work.title.clone(), work.labels().join(", "))
        };
        let watch = |number: u32| {
            json!({
                "taskId": format!("pull-request-watch:github.com/a/b#{number}"),
                "kind": "monitor",
                "description": format!("Watching pull request #{number}"),
            })
        };
        assert_eq!(
            title(json!([{ "taskId": "1", "kind": "command" }])).0,
            "Running a command"
        );
        let (both, labels) = title(json!([watch(1), watch(2)]));
        assert_eq!(both, "Running 2 monitors");
        assert_eq!(labels, "Watching pull requests #1 and #2");
        let mixed = title(json!([
            { "taskId": "1", "kind": "command", "description": "bun dev" },
            { "taskId": "2", "kind": "subagent", "description": "Subagent: Look" },
        ]));
        assert_eq!(mixed.0, "Waiting on 1 subagent and 1 command");
        assert_eq!(mixed.1, "Look, bun dev");
    }
}
