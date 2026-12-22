//! Guest links (`GuestShareControls.tsx`): the "Share with guest" dialog, the header's share
//! status with Stop sharing, and the guest's messages waiting at the end of the timeline.

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, BoxShadow, ClipboardItem, Context, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    Render, StatefulInteractiveElement, Styled, Task, Window, div, point, px, rgb,
};
use serde_json::{Value, json};
use t3_client::CallError;
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::errors::RpcError;

use crate::bridge;
use crate::session::Session;
use crate::settings::widgets::{fade, field, outline_button};
use crate::theme::{RADIUS, RADIUS_2XL, Theme};
use crate::ui::{ButtonKind, button, icon, theme};
use crate::{thread_view, time};

/// "Share with guest" is offered: the Guest links beta is on (Settings → Labs).
pub fn available(session: &Session) -> bool {
    session.server_settings["guestSharingEnabled"] == Value::Bool(true)
}

/// A thread's `guestShare`, from its projection's extra fields.
pub fn share(extra: &t3_client::t3_protocol::serde_util::Extra) -> Option<&Value> {
    extra.get("guestShare").filter(|share| !share.is_null())
}

fn guest(theme: &Theme) -> (Hsla, Hsla) {
    let line = rgb(0xe1_2a_fb).into();
    let text = if theme.is_dark() {
        rgb(0xf4_a8_ff)
    } else {
        rgb(0xc8_00_de)
    };
    (line, text.into())
}

/// `--guest-foreground`.
pub fn ink(theme: &Theme) -> Hsla {
    guest(theme).1
}

/// `--guest-surface`: a sent guest message's bubble.
pub fn surface(theme: &Theme) -> Hsla {
    crate::composer::mix(guest(theme).0, theme.message_surface, 0.14)
}

/// `GuestMessageName`: the guest's name over their message.
pub fn message_name(name: &str, theme: &Theme) -> gpui_kit::Div {
    div()
        .mr_1()
        .text_size(px(11.))
        .line_height(px(16.5))
        .text_color(guest(theme).1)
        .child(name.to_owned())
}

pub enum GuestShareEvent {
    Close,
}

enum Creating {
    Idle,
    Busy,
    Created(Entity<InputState>, String),
    Failed(String),
}

pub struct GuestShareDialog {
    session: Entity<Session>,
    thread_id: ThreadId,
    focus: FocusHandle,
    state: Creating,
    copied: bool,
    task: Option<Task<()>>,
}

impl EventEmitter<GuestShareEvent> for GuestShareDialog {}

impl Focusable for GuestShareDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// `GuestShareCreateError.message`.
fn create_error(error: &CallError) -> String {
    if let CallError::Failed(failure) = error
        && let RpcError::Other(value) = failure.as_ref()
    {
        let message = match value["reason"].as_str().unwrap_or_default() {
            "disabled" => "Guest links are off. Turn them on in Settings > Labs.",
            "connect_unavailable" => "Guest links need a running T3 Connect tunnel.",
            "thread_unavailable" => "This thread cannot be shared.",
            "read_failed" => "Failed to read the shared thread.",
            "changed" => "The guest link changed while it was being created.",
            _ => value["message"]
                .as_str()
                .unwrap_or("Could not create a guest link."),
        };
        return message.to_owned();
    }
    error.to_string()
}

impl GuestShareDialog {
    pub fn new(
        session: Entity<Session>,
        thread_id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            session,
            thread_id,
            focus,
            state: Creating::Idle,
            copied: false,
            task: None,
        }
    }

    fn close(&self, cx: &mut Context<Self>) {
        if !matches!(self.state, Creating::Busy) {
            cx.emit(GuestShareEvent::Close);
        }
    }

    pub fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        if matches!(self.state, Creating::Busy) {
            return;
        }
        self.state = Creating::Busy;
        cx.notify();
        let input = json!({"threadId": self.thread_id});
        let call =
            bridge::spawn(async move { client.call::<Value>("guestShare.create", input).await });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.state = match result {
                    Some(Ok(answer)) => {
                        let url = answer["url"].as_str().unwrap_or_default().to_owned();
                        let shown = url.clone();
                        let input = cx.new(|cx| InputState::new(window, cx).default_value(shown));
                        Creating::Created(input, url)
                    }
                    Some(Err(error)) => Creating::Failed(create_error(&error)),
                    None => Creating::Idle,
                };
                cx.notify();
            });
        }));
    }

    fn copy(&mut self, url: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(url));
        self.copied = true;
        cx.notify();
        self.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(2))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.copied = false;
                cx.notify();
            });
        }));
    }
}

impl Render for GuestShareDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let border: Hsla = if theme.is_dark() {
            gpui_kit::white().opacity(0.08)
        } else {
            theme.foreground.opacity(0.1)
        };
        let active = self
            .session
            .read(cx)
            .thread
            .read(cx)
            .detail
            .as_ref()
            .is_some_and(|detail| {
                detail.thread.id == self.thread_id && share(&detail.thread.extra).is_some()
            });
        let busy = matches!(self.state, Creating::Busy);
        let body = match &self.state {
            Creating::Created(input, url) => {
                let url = url.clone();
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        field(&theme, None).h(px(32.)).flex_1().min_w_0().child(
                            div().flex_1().min_w_0().child(
                                Input::new(input)
                                    .appearance(false)
                                    .readonly(true)
                                    .px_0()
                                    .h(px(30.))
                                    .text_sm(),
                            ),
                        ),
                    )
                    .child(
                        outline_button(
                            "guest-copy",
                            Some(if self.copied { "check" } else { "copy" }),
                            if self.copied { "Copied" } else { "Copy" },
                            false,
                            &theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.copy(url.clone(), cx))),
                    )
                    .into_any_element()
            }
            _ => div()
                .text_sm()
                .line_height(px(20.))
                .text_color(theme.muted_foreground)
                .child(if active {
                    "A new link ends the current one."
                } else {
                    "The link works once and expires in 24 hours."
                })
                .into_any_element(),
        };
        let accent = theme.accent;
        let footer = div()
            .flex()
            .items_center()
            .justify_end()
            .gap_2()
            .px_6()
            .py_4()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.muted.opacity(0.72))
            .rounded_b(RADIUS_2XL - px(1.))
            .map(|footer| {
                if matches!(self.state, Creating::Created(..)) {
                    return footer.child(
                        button("guest-done", "Done", ButtonKind::Primary, &theme)
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    );
                }
                footer
                    .child(
                        outline_button("guest-cancel", None, "Cancel", false, &theme)
                            .when(busy, |b| b.opacity(0.64))
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    )
                    .child(
                        button(
                            "guest-create",
                            if busy { "Creating..." } else { "Create link" },
                            ButtonKind::Primary,
                            &theme,
                        )
                        .when(busy, |b| b.opacity(0.64))
                        .on_click(cx.listener(|this, _, window, cx| this.create(window, cx))),
                    )
            });
        div()
            .id("guest-share")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .bg(crate::ui::backdrop(&theme))
            .occlude()
            .track_focus(&self.focus)
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close(cx)),
            )
            .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.close(cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .id("guest-share-card")
                    .relative()
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_w(px(512.))
                    .rounded(RADIUS_2XL)
                    .border_1()
                    .border_color(border)
                    .bg(theme.background)
                    .shadow(vec![BoxShadow {
                        color: gpui_kit::black().opacity(0.65),
                        offset: point(px(0.), px(24.)),
                        blur_radius: px(64.),
                        spread_radius: px(-24.),
                        inset: false,
                    }])
                    .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_6()
                            .pb_3()
                            .child(
                                div()
                                    .text_xl()
                                    .line_height(px(28.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("Share with guest"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .text_color(theme.muted_foreground)
                                    .child("The guest sees the thread as you do, including command output and the agent's reasoning. Each message they send waits for you."),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .px_6()
                            .pt_1()
                            .pb_6()
                            .child(body)
                            .children(match &self.state {
                                Creating::Failed(message) => Some(
                                    div()
                                        .mt_2()
                                        .text_xs()
                                        .line_height(px(16.))
                                        .text_color(theme.destructive)
                                        .child(message.clone()),
                                ),
                                _ => None,
                            }),
                    )
                    .child(footer)
                    .child(
                        div()
                            .id("guest-share-close")
                            .absolute()
                            .top_2()
                            .right_2()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(32.))
                            .rounded(RADIUS)
                            .cursor_pointer()
                            .hover(move |style| style.bg(accent))
                            .child(icon("x", px(16.), theme.muted_foreground))
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    ),
            )
    }
}

/// `GuestShareIndicator`: the shared thread's status in its header, with Stop sharing.
pub fn indicator(
    thread_id: &ThreadId,
    share: &Value,
    session: &Entity<Session>,
    theme: &Theme,
) -> AnyElement {
    let expired = share["expiresAt"]
        .as_str()
        .and_then(time::parse_iso_ms)
        .is_some_and(|expires| time::now_ms() >= expires);
    let status = match share["guestName"].as_str() {
        _ if expired => "Guest link expired".to_owned(),
        Some(name) => format!("{name} is a guest"),
        None => "Guest link active".to_owned(),
    };
    let session = session.clone();
    let thread_id = thread_id.clone();
    let id = stop_id(&share["id"]);
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .text_xs()
        .font_weight(FontWeight::NORMAL)
        .text_color(theme.muted_foreground)
        .child(icon("user-round", px(14.), theme.muted_foreground))
        .child(status)
        .child(
            quiet_button(id, "Stop sharing", theme).on_click(move |_, _, cx| {
                session.update(cx, |session, cx| {
                    session.stop_guest_share(thread_id.clone(), cx);
                });
            }),
        )
        .into_any_element()
}

fn stop_id(id: &Value) -> gpui_kit::SharedString {
    format!("guest-stop-{}", id.as_str().unwrap_or_default()).into()
}

/// `Button size="xs" variant="ghost-muted"`.
fn quiet_button(
    id: gpui_kit::SharedString,
    label: &'static str,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let (hover, ink) = (theme.accent, theme.foreground);
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(24.))
        .px_2()
        .rounded(RADIUS)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover).text_color(ink))
        .child(label)
}

/// `GuestPendingMessages`: each waits for Send or Dismiss.
pub fn pending(
    thread_id: &ThreadId,
    share: &Value,
    session: &Entity<Session>,
    theme: &Theme,
) -> Option<AnyElement> {
    let messages: Vec<&Value> = share["messages"]
        .as_array()?
        .iter()
        .filter(|message| message["status"] == "pending")
        .collect();
    if messages.is_empty() {
        return None;
    }
    let name = share["guestName"].as_str().unwrap_or("Guest");
    let line = guest(theme).0;
    let rows = messages.into_iter().map(|message| {
        let id = message["id"].as_str().unwrap_or_default().to_owned();
        let text = message["text"].as_str().unwrap_or_default().to_owned();
        let files: Vec<String> = message["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|file| file["name"].as_str().map(str::to_owned))
            .collect();
        let resolve = |send: bool| {
            let (session, thread_id, id) = (session.clone(), thread_id.clone(), id.clone());
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                session.update(cx, |session, cx| {
                    session.resolve_guest_message(thread_id.clone(), &id, send, cx);
                });
            }
        };
        div()
            .flex()
            .flex_col()
            .items_end()
            .gap_1()
            .child(message_name(name, theme))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .min_w_0()
                    .max_w(gpui_kit::relative(0.8))
                    .rounded(RADIUS_2XL)
                    .border_1()
                    .border_dashed()
                    .border_color(fade(line, 0.5))
                    .p_3()
                    .text_sm()
                    .line_height(px(22.75))
                    .text_color(theme.foreground)
                    .children(files.into_iter().map(|file| {
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded(RADIUS)
                            .border_1()
                            .border_color(theme.border)
                            .px_2()
                            .py_1()
                            .text_xs()
                            .child(icon("paperclip", px(14.), theme.muted_foreground))
                            .child(file)
                    }))
                    .when(!text.is_empty(), |bubble| bubble.child(text)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .pr_1()
                    .child(
                        quiet_button(format!("guest-dismiss-{id}").into(), "Dismiss", theme)
                            .on_click(resolve(false)),
                    )
                    .child(
                        button(
                            gpui_kit::SharedString::from(format!("guest-send-{id}")),
                            "Send",
                            ButtonKind::Primary,
                            theme,
                        )
                        .h(px(24.))
                        .px_2()
                        .text_xs()
                        .on_click(resolve(true)),
                    ),
            )
    });
    Some(
        thread_view::content_lane(div().flex().flex_col().gap_4().pb_4().children(rows))
            .into_any_element(),
    )
}
