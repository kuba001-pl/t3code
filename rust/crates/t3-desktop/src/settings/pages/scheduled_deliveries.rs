//! A webhook task's requests (`WebhookDeliveriesDialog`): the recent deliveries, then one
//! delivery's prompt, headers, query and body.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, rgb,
};
use serde_json::{Value, json};

use super::scheduled_editor::{label, panel, text_sm};
use super::scheduled_tasks::badge_label;
use super::wizard;
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::{SettingsView, widgets};
use crate::theme::Theme;

pub const DIALOG: &str = "scheduled-deliveries";

const TASK: &str = "dialog-sched-dtask";
const LIST: &str = "dialog-sched-dlist";
const SELECTED: &str = "dialog-sched-dselected";
const DETAIL: &str = "dialog-sched-ddetail";

pub fn is_open(view: &SettingsView) -> bool {
    wizard::kind(view).as_deref() == Some(DIALOG)
}

pub fn open(view: &mut SettingsView, task: Value, cx: &mut Context<SettingsView>) {
    view.scratch.retain(|key, _| !key.starts_with("dialog"));
    view.inputs.retain(|key, _| !key.starts_with("dialog-"));
    view.open_menu = None;
    view.scratch.insert("dialog".into(), json!(DIALOG));
    view.scratch.insert(TASK.into(), task);
    refresh(view, cx);
}

fn task_id(view: &SettingsView) -> String {
    view.scratch
        .get(TASK)
        .and_then(|task| task["id"].as_str())
        .unwrap_or_default()
        .to_owned()
}

/// Calls `method` and keeps its answer (or `{ "error" }`) under `key` while the dialog shows
/// the same task.
fn fetch(
    view: &mut SettingsView,
    key: &'static str,
    method: &'static str,
    payload: Value,
    cx: &mut Context<SettingsView>,
) {
    view.scratch.insert(key.into(), Value::Null);
    cx.notify();
    let id = task_id(view);
    let settings = cx.entity().downgrade();
    view.session.update(cx, |session, cx| {
        session.rpc(method, payload, cx, move |_, result, cx| {
            let _ = settings.update(cx, |view, cx| {
                if !is_open(view) || task_id(view) != id {
                    return;
                }
                view.scratch.insert(
                    key.into(),
                    result.unwrap_or_else(|error| json!({ "error": error })),
                );
                cx.notify();
            });
        });
    });
}

/// `scheduledTasks.listWebhookDeliveries` (the dialog's query and its Refresh).
fn refresh(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let id = task_id(view);
    fetch(
        view,
        LIST,
        "scheduledTasks.listWebhookDeliveries",
        json!({ "id": id, "acceptAnyOutcome": true }),
        cx,
    );
}

fn show(view: &mut SettingsView, delivery: String, cx: &mut Context<SettingsView>) {
    let id = task_id(view);
    view.scratch.insert(SELECTED.into(), json!(delivery));
    fetch(
        view,
        DETAIL,
        "scheduledTasks.getWebhookDelivery",
        json!({ "id": id, "deliveryId": delivery, "acceptAnyOutcome": true }),
        cx,
    );
}

/// `webhookDeliveryLabel`.
fn outcome_label(delivery: &Value) -> String {
    let outcome = delivery["outcome"].as_str().unwrap_or_default();
    let pending = delivery["pendingWindow"] == true;
    match outcome {
        "accepted" if pending => t("Opened window").into(),
        "accepted" => t("Ran").into(),
        "dispatch_failed" => t("Run failed").into(),
        "duplicate" => crate::i18n::meaning(0xa24c_fa94_1c85_17d5, "Duplicate").into(),
        "coalesced" => t("Coalesced").into(),
        "filtered" => t("Filtered").into(),
        "rejected_signature" => t("Bad signature").into(),
        "disabled" => t("Task paused").into(),
        "rate_limited" => t("Rate limited").into(),
        "expired" => t("Too old").into(),
        other => other.replace('_', " "),
    }
}

/// `Badge variant={deliveryOutcomeVariant(...)}`.
fn outcome_badge(delivery: &Value, theme: &Theme) -> gpui_kit::Div {
    let outcome = if delivery["pendingWindow"] == true {
        "coalesced"
    } else {
        delivery["outcome"].as_str().unwrap_or_default()
    };
    let tint = if theme.is_dark() { 0.16 } else { 0.08 };
    let success: Hsla = rgb(0x00_bc_7d).into();
    let label = outcome_label(delivery);
    match outcome {
        "accepted" => badge_label(label, theme.success_foreground, success.opacity(tint)),
        "duplicate" | "coalesced" | "disabled" | "rate_limited" | "expired" => {
            badge_label(label, theme.warning_foreground, theme.warning.opacity(tint))
        }
        "dispatch_failed" | "rejected_signature" => badge_label(
            label,
            theme.error_foreground,
            theme.destructive.opacity(tint),
        ),
        _ => badge_label(
            label,
            theme.foreground,
            if theme.is_dark() {
                widgets::fade(theme.input, 0.32)
            } else {
                theme.background
            },
        )
        .border_1()
        .border_color(theme.input),
    }
}

fn received(delivery: &Value) -> String {
    let at = delivery["receivedAt"].as_str().unwrap_or_default();
    crate::time::relative_ago(at, crate::time::now())
}

/// `DeliveryBlock`: a label over a `pre` (`max-h-64 rounded-md bg-muted p-2 text-xs`).
fn block(id: &str, title: &str, body: String, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(label(title.to_owned(), theme))
        .child(
            div()
                .id(SharedString::from(format!("sched-delivery-{id}")))
                .max_h(dp(256.))
                .overflow_y_scroll()
                .rounded(dp(6.))
                .bg(theme.muted)
                .p_2()
                .font_family("monospace")
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.foreground)
                .child(body),
        )
        .into_any_element()
}

fn detail(delivery: &Value, theme: &Theme) -> AnyElement {
    let muted = theme.muted_foreground;
    let pending = delivery["pendingWindow"] == true;
    let missing: Vec<&str> = delivery["missingFields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let headers = delivery["headers"]
        .as_object()
        .map(|headers| {
            headers
                .iter()
                .map(|(name, value)| format!("{name}: {}", value.as_str().unwrap_or_default()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let prompt = delivery["renderedPrompt"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if pending {
                t("Run scheduled when the window closes; no run started yet.").into()
            } else {
                t("No run was started for this request.").into()
            }
        });
    let query = delivery["query"].as_str().unwrap_or_default();
    let body = delivery["body"].as_str().unwrap_or_default();
    div()
        .flex()
        .flex_col()
        .gap_4()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .text_sm()
                .line_height(dp(20.))
                .child(outcome_badge(delivery, theme))
                .child(div().text_color(theme.foreground).child(format!(
                    "{} · {}",
                    delivery["method"].as_str().unwrap_or_default(),
                    received(delivery)
                )))
                .when(delivery["signatureVerified"] == true, |row| {
                    row.child(div().text_color(muted).child(t("Signature verified")))
                }),
        )
        .children(delivery["error"].as_str().map(|error| {
            text_sm(
                error.to_owned(),
                if delivery["outcome"] == "filtered" {
                    muted
                } else {
                    theme.destructive
                },
            )
        }))
        .child(block(
            "prompt",
            if pending {
                t("Scheduled run")
            } else {
                t("Prompt sent to the agent")
            },
            prompt,
            theme,
        ))
        .when(!missing.is_empty(), |column| {
            column.child(text_sm(
                tr!("Empty placeholders: {fields}", fields = missing.join(", ")),
                muted,
            ))
        })
        .child(block("headers", t("Headers"), headers, theme))
        .when(!query.is_empty(), |column| {
            column.child(block("query", t("Query"), query.to_owned(), theme))
        })
        .child(block(
            "body",
            if delivery["bodyTruncated"] == true {
                t("Body (truncated)")
            } else {
                t("Body")
            },
            if body.is_empty() {
                "(empty)".into()
            } else {
                body.to_owned()
            },
            theme,
        ))
        .into_any_element()
}

fn rows(deliveries: &[Value], theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    let muted = theme.muted_foreground;
    let hover = theme.accent.opacity(0.4);
    div()
        .flex()
        .flex_col()
        .children(deliveries.iter().enumerate().map(|(index, delivery)| {
            let id = delivery["id"].as_str().unwrap_or_default().to_owned();
            let missing = delivery["missingFields"].as_array().map_or(0, Vec::len);
            div()
                .id(SharedString::from(format!("sched-delivery-row-{index}")))
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .py_2()
                .when(index > 0, |row| row.border_t_1().border_color(theme.border))
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.foreground)
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .child(outcome_badge(delivery, theme))
                .child(delivery["method"].as_str().unwrap_or_default().to_owned())
                .child(div().text_color(muted).child(received(delivery)))
                .children(
                    delivery["error"]
                        .as_str()
                        .filter(|_| delivery["outcome"] == "filtered")
                        .map(|error| div().text_color(muted).child(error.to_owned())),
                )
                .when(missing > 0, |row| {
                    row.child(
                        div()
                            .text_color(muted)
                            .child(tr!("{count} empty placeholders", count = missing)),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| show(this, id.clone(), cx)))
        }))
        .into_any_element()
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let muted = theme.muted_foreground;
    let title = view
        .scratch
        .get(TASK)
        .and_then(|task| task["title"].as_str())
        .unwrap_or_default()
        .to_owned();
    let list = view.scratch.get(LIST).cloned().unwrap_or(Value::Null);
    let selected = view
        .scratch
        .get(SELECTED)
        .and_then(Value::as_str)
        .map(str::to_owned);
    let detail_value = view.scratch.get(DETAIL).cloned().unwrap_or(Value::Null);
    let error = if selected.is_none() {
        list["error"].as_str().map(str::to_owned)
    } else {
        detail_value["error"].as_str().map(str::to_owned)
    };
    let body: Option<AnyElement> = if selected.is_some() {
        if detail_value.is_null() {
            Some(text_sm(t("Loading delivery…"), muted).into_any_element())
        } else {
            detail_value["delivery"]
                .is_object()
                .then(|| detail(&detail_value["delivery"], theme))
        }
    } else if list.is_null() {
        Some(text_sm(t("Loading deliveries…"), muted).into_any_element())
    } else {
        list["deliveries"].as_array().map(|deliveries| {
            if deliveries.is_empty() {
                text_sm(t("No requests yet."), muted).into_any_element()
            } else {
                rows(deliveries, theme, cx)
            }
        })
    };
    let content = div()
        .flex()
        .flex_col()
        .gap_4()
        .children(error.map(|error| text_sm(error, theme.destructive)))
        .children(body);
    let back_or_refresh = if selected.is_some() {
        widgets::outline_button("sched-deliveries-back", None, t("Back"), false, theme).on_click(
            cx.listener(|this, _, _, cx| {
                this.scratch.remove(SELECTED);
                this.scratch.remove(DETAIL);
                cx.notify();
            }),
        )
    } else {
        let pending = list.is_null();
        widgets::outline_button("sched-deliveries-refresh", None, t("Refresh"), false, theme)
            .when(pending, |button| button.opacity(0.64))
            .when(!pending, |button| {
                button.on_click(cx.listener(|this, _, _, cx| refresh(this, cx)))
            })
    };
    let footer = wizard::bordered_footer(
        vec![
            back_or_refresh.into_any_element(),
            wizard::primary_button("sched-deliveries-done", t("Done"), false, theme)
                .on_click(cx.listener(|this, _, window, cx| {
                    wizard::close(this, cx);
                    window.focus(&this.focus_handle_of(), cx);
                }))
                .into_any_element(),
        ],
        theme,
    );
    wizard::card(
        "sched-deliveries",
        672.,
        vec![
            wizard::header(
                &tr!("Deliveries · {}", _ = title),
                Some(
                    div()
                        .child(t("Recent requests to this task's webhook URL."))
                        .into_any_element(),
                ),
                None,
                theme,
            ),
            panel("sched-deliveries-panel", content),
            footer,
        ],
        theme,
        cx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_read_like_the_web() {
        assert_eq!(outcome_label(&json!({ "outcome": "accepted" })), "Ran");
        assert_eq!(
            outcome_label(&json!({ "outcome": "accepted", "pendingWindow": true })),
            "Opened window"
        );
        assert_eq!(
            outcome_label(&json!({ "outcome": "rejected_signature" })),
            "Bad signature"
        );
        assert_eq!(outcome_label(&json!({ "outcome": "new_kind" })), "new kind");
    }
}
