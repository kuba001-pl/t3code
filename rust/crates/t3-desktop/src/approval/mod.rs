//! Approvals: the card in the timeline (`TimelinePendingApprovalRow.tsx`), its answers
//! (`ComposerPendingApprovalActions.tsx`), and what a thread's subagents and side chats ask
//! above the composer (`ChildThreadApprovals.tsx`).

mod text;

use std::collections::HashSet;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, Render, RenderOnce, ScrollHandle, SharedString,
    StatefulInteractiveElement, StyleRefinement, Styled, Subscription, Window, anchored, deferred,
    div, point, px,
};
use serde_json::{Value, json};
use t3_client::store::{ShellState, ThreadDetail};
use t3_client::t3_protocol::common::{ApprovalDecision, ThreadId};
use t3_client::t3_protocol::shell::ThreadShell;
use t3_client::t3_protocol::thread::{
    ResponseCapability, RuntimeRequest, RuntimeRequestStatus, TurnItem, TurnItemBody,
};

use crate::i18n::t;
use crate::menu;
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::session::{Selection, Session};
use crate::theme::{Theme, radius, radius_xl};
use crate::ui::{ButtonKind, Tipped as _, button, icon, theme};
use crate::work_log::{Span, selectable};

const ASK_RULE: &str = "Full access skips approvals, but an ask rule in the agent's own settings matches this action, so it still asks. Remove or narrow that rule to stop these prompts.";
const PROVIDER_CHECK: &str = "Full access skips approvals, but the agent still stops for a few safety checks of its own that no setting can skip, such as a delete whose path it can't verify. T3 Code can't turn these off, so check the request and approve it if it's what you expect.";
const PUSH_HOOKS: &str = "Run this repository's push hooks?";

pub fn is_approval(kind: &str) -> bool {
    !matches!(kind, "user_input" | "auth_refresh" | "dynamic_tool_call")
}

fn title(kind: &str) -> &'static str {
    match kind {
        "command" => t("Command approval"),
        "file-change" => t("File change approval"),
        "file-read" => t("File read approval"),
        "mcp-elicitation" => t("App access approval"),
        _ => t("App permission approval"),
    }
}

/// `ThreadPendingApproval`.
#[derive(Clone)]
struct Approval {
    id: String,
    kind: String,
    /// The approval's own item: `prompt`, `reason`, `appName`, `options` and the rest.
    item: Value,
    live: bool,
}

impl Approval {
    fn of(request: &RuntimeRequest, item: Option<&TurnItem>) -> Self {
        let item = match item.map(|item| &item.body) {
            Some(TurnItemBody::ApprovalRequest { extra, .. }) => Value::Object(extra.clone()),
            _ => Value::Null,
        };
        Self {
            id: request.id.clone(),
            kind: request.kind.clone(),
            item,
            live: matches!(request.response_capability, ResponseCapability::Live(_)),
        }
    }

    fn text(&self, field: &str) -> Option<&str> {
        self.item[field].as_str().filter(|text| !text.is_empty())
    }

    /// Why it asks although the thread runs with full access.
    fn override_reason(&self) -> Option<&'static str> {
        self.text("fullAccessOverride").map(|cause| match cause {
            "ask_rule" => t(ASK_RULE),
            _ => t(PROVIDER_CHECK),
        })
    }

    /// Its answers: the decision, the label, and what the provider warns about.
    fn options(&self) -> Vec<Choice> {
        let given = self.item["options"].as_array();
        given.map_or_else(
            || {
                [
                    (
                        ApprovalDecision::Cancel,
                        crate::i18n::meaning(0xc4a6_1442_7d04_5f96, "Cancel"),
                    ),
                    (ApprovalDecision::Decline, t("Decline")),
                    (
                        ApprovalDecision::AcceptForSession,
                        t("Always allow this session"),
                    ),
                    (
                        ApprovalDecision::Accept,
                        crate::i18n::meaning(0xa339_47f1_7a81_a235, "Approve"),
                    ),
                ]
                .map(|(decision, label)| Choice {
                    decision,
                    label: label.into(),
                    warning: None,
                })
                .to_vec()
            },
            |given| {
                given
                    .iter()
                    .filter_map(|option| {
                        Some(Choice {
                            decision: serde_json::from_value(option["decision"].clone()).ok()?,
                            label: option["label"].as_str()?.to_owned().into(),
                            warning: option["warning"]
                                .as_str()
                                .map(|text| text.to_owned().into()),
                        })
                    })
                    .collect()
            },
        )
    }

    /// The question's text: what will run, or the hooks a push would.
    fn asked(&self, sans: bool, theme: &Theme, window: &mut Window, cx: &mut App) -> Div {
        let hooks = &self.item["pushHooks"];
        if hooks.is_object() {
            return div()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().text_color(theme.foreground).child(t(PUSH_HOOKS)))
                .child(push_hooks(hooks, theme));
        }
        let fallback = if sans { title(&self.kind) } else { &self.kind };
        let shown = self.text("prompt").unwrap_or(fallback);
        approval_text(&self.id, shown, sans, theme, window, cx)
    }
}

#[derive(Clone)]
struct Choice {
    decision: ApprovalDecision,
    label: SharedString,
    warning: Option<SharedString>,
}

/// `PushHooksApprovalDetails`.
fn push_hooks(hooks: &Value, theme: &Theme) -> Div {
    let list = |field: &str| hooks[field].as_array().cloned().unwrap_or_default();
    let mut rows = vec![(t("Branch"), None, hooks["branch"].clone())];
    rows.extend((list("files").into_iter()).map(|file| (t("Hook file"), None, file)));
    rows.extend(list("commands").into_iter().map(|hook| {
        let name = hook["name"].as_str().map(str::to_owned);
        (t("Configured hook"), name, hook["command"].clone())
    }));
    let column = || div().flex().flex_col().gap(dp(2.));
    let label_width = if rows.len() > 1 { dp(94.) } else { dp(38.) };
    column()
        .text_xs()
        .line_height(dp(16.))
        .children(rows.into_iter().map(|(label, name, code)| {
            let code = code.as_str().unwrap_or_default().to_owned();
            div()
                .flex()
                .gap_3()
                .child(
                    div()
                        .flex_none()
                        .min_w(label_width)
                        .text_color(theme.foreground.opacity(0.8))
                        .child(label),
                )
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .gap_2()
                        .text_color(theme.foreground)
                        .children(name.map(|name| div().flex_none().child(name)))
                        .child(div().min_w_0().font_family(mono_font()).child(code)),
                )
        }))
}

/// `ApprovalText`.
fn approval_text(
    id: &str,
    source: &str,
    sans: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut App,
) -> Div {
    let parts = text::parts(source);
    let (head, head_clipped) = text_box(id, &parts.head, (sans, false), theme, window, cx);
    let note = |text: String| {
        div()
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.warning_foreground)
            .child(text)
    };
    let column = div().flex().flex_col().gap_2().child(head);
    let Some((tail, hidden)) = &parts.tail else {
        return column.when(head_clipped, |column| {
            column.child(note(t("Scroll to read all of it.").into()))
        });
    };
    let count = crate::locale::number(hidden);
    let end = format!("{id}/end");
    let (tail, tail_clipped) = text_box(&end, tail, (sans, true), theme, window, cx);
    column
        .child(note(tr!(
            "… {hidden} characters in the middle are not shown. The text ends with:",
            hidden = count
        )))
        .child(tail)
        .when(head_clipped || tail_clipped, |column| {
            column.child(note(t("Scroll each part to read all of it.").into()))
        })
}

/// A part in its own scroll box, and whether it runs past it. `from_end` opens at the last line.
fn text_box(
    id: &str,
    part: &text::Part,
    (sans, from_end): (bool, bool),
    theme: &Theme,
    window: &mut Window,
    cx: &mut App,
) -> (AnyElement, bool) {
    let key = SharedString::from(format!("{id}/box"));
    let scroll = window.use_keyed_state(key.clone(), cx, |_, _| {
        let handle = ScrollHandle::new();
        if from_end {
            handle.scroll_to_bottom();
        }
        handle
    });
    let clipped =
        window.use_keyed_state(SharedString::from(format!("{id}/clipped")), cx, |_, _| {
            false
        });
    let ink = if sans {
        theme.muted_foreground
    } else {
        theme.foreground
    };
    let mut style = StyleRefinement::default()
        .bg(gpui_kit::transparent_black())
        .p_0()
        .text_size(dp(12.))
        .line_height(dp(20.))
        .text_color(ink)
        .font_family(if sans {
            crate::prefs::ui_font()
        } else {
            mono_font()
        });
    let widths = &mut style.border_widths;
    for side in [
        &mut widths.top,
        &mut widths.bottom,
        &mut widths.left,
        &mut widths.right,
    ] {
        *side = Some(px(0.).into());
    }
    let surface = theme
        .warning
        .opacity(if theme.is_dark() { 0.16 } else { 0.08 });
    let spans: Vec<Span> = (part.named.iter())
        .map(|range| Span {
            range: range.clone(),
            ink: Some(theme.warning_foreground),
            background: Some(surface),
        })
        .collect();
    let shown = selectable(id, (&part.text, None), ink, style, &spans, window, cx);
    let handle = scroll.read(cx).clone();
    let (known, measured) = (clipped.clone(), handle.clone());
    let element = div()
        .id(key)
        .max_h(dp(160.))
        .overflow_y_scroll()
        .track_scroll(&handle)
        .child(shown);
    let probe = gpui_kit::canvas(
        move |_, window, cx| {
            let past = measured.max_offset().y > px(1.);
            if *known.read(cx) != past {
                window.defer(cx, move |_, cx| {
                    known.update(cx, |known, cx| {
                        *known = past;
                        cx.notify();
                    });
                });
            }
        },
        |_, (), _, _| {},
    );
    let element = div()
        .relative()
        .child(element)
        .child(probe.absolute().size_0());
    (element.into_any_element(), *clipped.read(cx))
}

/// `ComposerPendingApprovalActions`: Decline and Approve, and the rest under the ellipsis.
#[derive(IntoElement)]
struct Actions {
    approval: Approval,
    session: Entity<Session>,
}

impl RenderOnce for Actions {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { approval, session } = self;
        let theme = &theme(cx).clone();
        let id = approval.id.clone();
        let named = |name: &str| SharedString::from(format!("{name}-{id}"));
        let (locked, disabled) = {
            let session = session.read(cx);
            // One click sends one response: the buttons go inert once it is on its way.
            let responding = session.responding.contains(&approval.id);
            let locked = session.grants.deny("orchestration:operate");
            (locked, locked || responding || !approval.live)
        };
        let open = window.use_keyed_state(named("approval-menu"), cx, |_, _| false);
        let is_open = *open.read(cx) && !disabled && !locked;
        let respond = {
            let (session, id, open) = (session.clone(), approval.id.clone(), open.clone());
            move |decision: ApprovalDecision, cx: &mut App| {
                open.update(cx, |open, cx| {
                    *open = false;
                    cx.notify();
                });
                session.update(cx, |session, cx| {
                    session.respond_approval(id.clone(), decision, cx);
                });
            }
        };
        let is_first = |decision| {
            matches!(
                decision,
                ApprovalDecision::Decline | ApprovalDecision::Accept
            )
        };
        let (first, more): (Vec<_>, Vec<_>) =
            (approval.options().into_iter()).partition(|choice| is_first(choice.decision));
        let ring = crate::work_log::ring(theme);
        let buttons_ring = ring.clone();
        let buttons = first.into_iter().map(|choice| {
            let approves = choice.decision == ApprovalDecision::Accept;
            let kind = match (approves, disabled) {
                (true, true) => ButtonKind::PrimaryDisabled,
                (true, false) => ButtonKind::Primary,
                (false, _) => ButtonKind::Outline,
            };
            let ink = if approves {
                theme.primary_foreground
            } else {
                theme.foreground
            };
            let warned = choice.warning.is_some();
            let label = if warned { "" } else { &*choice.label }.to_owned();
            let respond = respond.clone();
            let ring = buttons_ring.clone();
            button(
                named(if approves { "approve" } else { "decline" }),
                label,
                kind,
                theme,
            )
            .when(warned, |button| {
                button
                    .child(icon("triangle-alert", dp(12.), ink))
                    .child(choice.label)
            })
            .when_some(choice.warning, crate::ui::Tipped::tip)
            .when(disabled && !approves, |button| button.opacity(0.64))
            .when(!disabled, |button| {
                button
                    .tab_index(0)
                    .focus_visible(move |style| style.shadow(vec![ring.clone()]))
                    .on_click(move |_, _, cx| respond(choice.decision, cx))
            })
        });
        let hover = theme.accent;
        let toggle = open.clone();
        let trigger = div()
            .id(named("approval-more"))
            .flex()
            .items_center()
            .justify_center()
            .size(dp(28.))
            .rounded(radius())
            .border_1()
            .border_color(theme.input)
            .bg(crate::settings::widgets::outline_bg(theme))
            .when(disabled, |button| button.opacity(0.64))
            .when(!disabled, |button| {
                button
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .when(is_open, |button| button.bg(hover))
                    .tab_index(0)
                    .focus_visible(move |style| style.shadow(vec![ring.clone()]))
                    .on_click(move |_, _, cx| {
                        toggle.update(cx, |open, cx| {
                            *open = !*open;
                            cx.notify();
                        });
                    })
            })
            .child(icon("ellipsis", dp(16.), theme.muted_foreground));
        let popup = is_open.then(|| {
            let close = open.clone();
            let rows = more.iter().cloned().enumerate().map(|(index, choice)| {
                let respond = respond.clone();
                menu::row(("approval-option", index), theme)
                    .when(choice.warning.is_some(), |row| {
                        row.child(icon("triangle-alert", dp(12.), theme.warning))
                    })
                    .child(menu::Name(choice.label))
                    .when_some(choice.warning, crate::ui::Tipped::tip)
                    .on_click(move |_, _, cx| respond(choice.decision, cx))
            });
            deferred(
                div().absolute().top_0().right_0().size_0().child(
                    anchored()
                        .anchor(gpui_kit::Anchor::BottomRight)
                        .offset(point(px(0.), dp(-4.)))
                        .snap_to_window_with_margin(dp(4.))
                        .child(
                            menu::surface(theme)
                                .id(named("approval-popup"))
                                .on_mouse_down_out(move |_, window, cx| {
                                    let close = close.clone();
                                    // After the trigger's own click, which would open it again.
                                    window.defer(cx, move |_, cx| {
                                        close.update(cx, |open, cx| {
                                            *open = false;
                                            cx.notify();
                                        });
                                    });
                                })
                                .children(rows),
                        ),
                ),
            )
            .with_priority(2)
        });
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .children(buttons)
            .when(!more.is_empty(), |row| {
                row.child(div().relative().child(trigger).children(popup))
            })
    }
}

/// The card in the timeline.
#[derive(IntoElement)]
pub struct Card {
    approval: Approval,
    pending: bool,
    session: Entity<Session>,
}

impl Card {
    pub fn of(item: &TurnItem, detail: &ThreadDetail, session: &Entity<Session>) -> Option<Self> {
        let TurnItemBody::ApprovalRequest { request_id, .. } = &item.body else {
            return None;
        };
        let request = detail.runtime_request(request_id)?;
        Some(Self {
            approval: Approval::of(request, Some(item)),
            pending: request.status == RuntimeRequestStatus::Pending,
            session: session.clone(),
        })
    }
}

impl RenderOnce for Card {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = &theme(cx).clone();
        let approval = &self.approval;
        let hooks = approval.item["pushHooks"].is_object();
        let heading = if hooks {
            t("Push hooks approval")
        } else {
            title(&approval.kind)
        };
        let muted = |text: &str| {
            div()
                .min_w_0()
                .text_color(theme.muted_foreground)
                .child(text.to_owned())
        };
        let asked = approval.asked(approval.kind != "command", theme, window, cx);
        let (reason, app) = (approval.text("reason"), approval.text("appName"));
        div()
            .flex()
            .flex_col()
            .gap(dp(10.))
            .my(dp(6.))
            .rounded(radius_xl())
            .border_1()
            .border_color(theme.border.opacity(0.6))
            .bg(theme.card)
            .p_3()
            .text_xs()
            .line_height(dp(16.))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .mt(dp(2.))
                                    .child(icon("shield", dp(16.), theme.warning)),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(dp(20.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(heading),
                            )
                            .children(app.map(|app| muted(app).truncate().pt(dp(3.)))),
                    )
                    .children(approval.override_reason().map(|why| {
                        let foreground = theme.foreground;
                        div()
                            .id("why-asked")
                            .flex_none()
                            .pt(dp(2.))
                            .cursor_pointer()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .hover(move |style| style.text_color(foreground).underline())
                            .child(t("Why am I being asked this?"))
                            .tip(why)
                    })),
            )
            .child(
                div()
                    .min_w_0()
                    .rounded(radius())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .px(dp(10.))
                    .py_2()
                    .child(asked),
            )
            .children(reason.map(muted))
            .when(self.pending && !approval.live, |card| {
                card.child(div().text_color(theme.warning).child(t(
                    "Provider process is gone. Interrupt or restart the run to respond.",
                )))
            })
            .when(self.pending && approval.live, |card| {
                card.child(div().flex().justify_end().child(Actions {
                    approval: approval.clone(),
                    session: self.session.clone(),
                }))
            })
    }
}

/// `ChildThreadApprovals`. A child is followed only while it asks for approval.
pub struct ChildApprovals {
    session: Entity<Session>,
    children: Vec<Child>,
    /// What `children` was last read from.
    seen: (u64, Option<ThreadId>),
    _follow: Subscription,
}

struct Child {
    id: ThreadId,
    session: Entity<Session>,
    _follow: [Subscription; 2],
}

/// Those that ask for approval.
fn asking<'a>(shell: &'a ShellState, environment: &Value, thread: &str) -> Vec<&'a ThreadShell> {
    children(shell, environment, thread, |thread| {
        (thread.pending_runtime_request.as_ref()).is_some_and(|request| is_approval(&request.kind))
    })
}

/// The subagents and side chats under a thread, at any depth, that ask for something.
pub fn children<'a>(
    shell: &'a ShellState,
    environment: &Value,
    thread: &str,
    asks: impl Fn(&ThreadShell) -> bool,
) -> Vec<&'a ThreadShell> {
    if !shell.threads.values().any(&asks) {
        return Vec::new();
    }
    let parent_of = |child: &'a ThreadShell| -> Option<&'a str> {
        let lineage = &child.lineage;
        let subagent = lineage.relationship_to_parent.as_deref() == Some("subagent");
        if (subagent || child.is_side_chat()) && lineage.parent_thread_id.is_some() {
            return lineage.parent_thread_id.as_deref();
        }
        let from = child.extra.get("delegatedFrom")?;
        from["threadId"].as_str()
    };
    let mut seen = HashSet::from([thread]);
    let mut pending = vec![thread];
    let mut found = Vec::new();
    while let Some(parent) = pending.pop() {
        for child in shell.threads.values() {
            if parent_of(child) != Some(parent) || !seen.insert(&child.id) {
                continue;
            }
            // The same id on two machines is two threads.
            let from = child.extra.get("delegatedFrom");
            if parent == thread
                && !environment.is_null()
                && from.is_some_and(|from| {
                    !from["environmentId"].is_null() && from["environmentId"] != *environment
                })
            {
                continue;
            }
            pending.push(&child.id);
            if asks(child) {
                found.push(child);
            }
        }
    }
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found
}

impl ChildApprovals {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let follow = cx.observe(&session, |this, _, cx| this.follow(cx));
        let mut approvals = Self {
            session,
            children: Vec::new(),
            seen: (u64::MAX, None),
            _follow: follow,
        };
        approvals.follow(cx);
        approvals
    }

    fn follow(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let open = match &session.selection {
            Selection::Thread(id) => Some(id.clone()),
            _ => None,
        };
        let seen = (session.shell_version, open);
        if self.seen == seen {
            return;
        }
        let environment = json!(session.environment_id());
        let asking: Vec<ThreadId> = (seen.1.as_ref())
            .map(|thread| asking(&session.shell, &environment, thread))
            .unwrap_or_default()
            .into_iter()
            .map(|thread| thread.id.clone())
            .collect();
        self.seen = seen;
        if asking.is_empty() && self.children.is_empty() {
            return;
        }
        self.children.retain(|child| asking.contains(&child.id));
        for id in asking {
            if self.children.iter().any(|child| child.id == id) {
                continue;
            }
            let host = self.session.clone();
            let session = cx.new(|cx| Session::hosted(host, id.clone(), cx));
            let thread = session.read(cx).thread.clone();
            let follow = [
                cx.observe(&session, |_, _, cx| cx.notify()),
                cx.observe(&thread, |_, _, cx| cx.notify()),
            ];
            self.children.push(Child {
                id,
                session,
                _follow: follow,
            });
        }
        cx.notify();
    }
}

impl Render for ChildApprovals {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &theme(cx).clone();
        let mut cards: Vec<AnyElement> = Vec::new();
        for child in &self.children {
            let session = child.session.read(cx);
            let Some(shell) = session.shell.threads.get(&child.id) else {
                continue;
            };
            let name = shell.title.clone();
            let notice = session.thread_failure().cloned();
            let approvals: Vec<Approval> = {
                let thread = session.thread.read(cx);
                let requests = thread.detail.iter().flat_map(|detail| {
                    let pending = detail.runtime_requests.iter().filter(|request| {
                        request.status == RuntimeRequestStatus::Pending
                            && is_approval(&request.kind)
                    });
                    pending.map(|request| Approval::of(request, item_of(detail, &request.id)))
                });
                requests.collect()
            };
            for approval in approvals {
                let error = notice.clone();
                let asked = approval.asked(false, theme, window, cx);
                let line = |text: SharedString, ink: Hsla| div().mt_2().text_color(ink).child(text);
                let muted = theme.muted_foreground;
                let app = approval.text("appName").map(|app| app.to_owned().into());
                let reason = approval.text("reason").map(|why| why.to_owned().into());
                let card = div()
                    .rounded(radius())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .p_3()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.foreground)
                    .child(
                        div()
                            .mb_2()
                            .font_weight(FontWeight::MEDIUM)
                            .child(tr!("Approval needed from {}", _ = name)),
                    )
                    .child(asked)
                    .children(app.map(|app| line(app, muted)))
                    .when(!approval.live, |card| {
                        let gone = t("Provider process is gone. Interrupt or restart the child thread to respond.");
                        card.child(line(gone.into(), theme.warning))
                    })
                    .children(reason.map(|reason| line(reason, muted)))
                    .children(approval.override_reason().map(|why| line(why.into(), muted)))
                    .child(div().mt_2().child(Actions {
                        approval,
                        session: child.session.clone(),
                    }))
                    .children(error.map(|error| line(error, theme.destructive)));
                cards.push(card.into_any_element());
            }
        }
        div().when(!cards.is_empty(), |list| {
            list.child(
                div()
                    .id("child-approvals")
                    .mb_2()
                    .max_h(dp(320.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .overflow_y_scroll()
                    .children(cards.into_iter().map(|card| div().flex_none().child(card))),
            )
        })
    }
}

fn item_of<'a>(detail: &'a ThreadDetail, request: &str) -> Option<&'a TurnItem> {
    detail.rows.iter().rev().map(|row| &row.item).find(|item| {
        matches!(&item.body, TurnItemBody::ApprovalRequest { request_id, .. } if request_id == request)
    })
}
