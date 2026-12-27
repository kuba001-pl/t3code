//! "Create pairing link" (`AuthorizedClientsHeaderAction`): a label, the scopes the link grants,
//! then `POST /api/auth/pairing-token`.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::{Value, json};

use super::connections::{SCOPES, held_scopes};
use super::dialogs;
use super::wizard;
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::{Theme, radius};
use crate::ui::icon;

const LABEL: &str = "dialog-pairing-label";
const SELECTED: &str = "dialog-pairing-scopes";
const BUSY: &str = "dialog-pairing-busy";

/// `AuthStandardClientScopes`.
const STANDARD: [&str; 16] = [
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
];

/// The "Read only" preset.
const READ_ONLY: [&str; 4] = [
    "orchestration:read",
    "filesystem:read",
    "diagnostics:read",
    "terminal:read",
];

/// The picked scopes, in pick order; the standard set until the dialog's first edit.
fn picked(view: &SettingsView) -> Vec<String> {
    match view.scratch.get(SELECTED).and_then(Value::as_array) {
        Some(list) => list
            .iter()
            .filter_map(|scope| scope.as_str().map(str::to_owned))
            .collect(),
        None => STANDARD.iter().map(|scope| (*scope).to_owned()).collect(),
    }
}

fn set_picked(view: &mut SettingsView, scopes: Vec<String>) {
    view.scratch.insert(SELECTED.into(), Value::from(scopes));
}

/// `togglePairingScopeSelection`: terminal input needs terminal output, and loses it with it.
fn toggle(current: &[String], scope: &str, checked: bool) -> Vec<String> {
    let mut next: Vec<String> = current.iter().filter(|s| *s != scope).cloned().collect();
    if !checked {
        if scope == "terminal:read" {
            next.retain(|s| s != "terminal:operate");
        }
        return next;
    }
    next.push(scope.to_owned());
    if scope == "terminal:operate" && !next.iter().any(|s| s == "terminal:read") {
        next.push("terminal:read".to_owned());
    }
    next
}

/// The picks this client may hand out (`selectedScopes`).
fn selected(view: &SettingsView, cx: &gpui_kit::App) -> Vec<String> {
    let delegatable = held_scopes(view, cx);
    picked(view)
        .into_iter()
        .filter(|scope| delegatable.contains(scope))
        .collect()
}

fn create(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let scopes = selected(view, cx);
    if scopes.is_empty() || view.scratch.contains_key(BUSY) {
        return;
    }
    let Some((base, token)) = view.session.read(cx).media().cloned() else {
        return;
    };
    let label = dialogs::text(view, LABEL).trim().to_owned();
    let mut body = json!({ "scopes": scopes });
    if !label.is_empty() {
        body["label"] = Value::from(label);
    }
    view.scratch.insert(BUSY.into(), Value::Bool(true));
    cx.notify();
    let request = crate::bridge::spawn(async move {
        t3_client::http::post_json(&base, &token, "/api/auth/pairing-token", &body)
            .await
            .map_err(|error| error.to_string())
    });
    cx.spawn(async move |this, cx| {
        let result = request.await;
        let _ = this.update(cx, |this, cx| {
            this.scratch.remove(BUSY);
            match result {
                Some(Ok(created)) => {
                    super::connections::pairing_link_created(this, &created);
                    wizard::close(this, cx);
                    this.data.remove("auth-access");
                    super::opened(this, cx);
                }
                Some(Err(error)) => crate::toast::show(
                    crate::toast::Toast::new(
                        crate::toast::Kind::Error,
                        t("Could not create pairing URL"),
                    )
                    .description(error),
                    cx,
                ),
                None => {}
            }
            cx.notify();
        });
    })
    .detach();
}

/// `Checkbox` (`size-4 rounded-[.25rem]`), checked with the primary fill.
pub fn checkbox(checked: bool, disabled: bool, theme: &Theme) -> AnyElement {
    let dark = theme.is_dark();
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(16.))
        .rounded(dp(4.))
        .border_1()
        .map(|mark| {
            if checked {
                mark.bg(theme.primary)
                    .border_color(theme.primary)
                    .child(icon("checkbox-check", dp(12.), theme.primary_foreground))
            } else {
                mark.border_color(theme.input).bg(if dark {
                    widgets::fade(theme.input, 0.32)
                } else {
                    theme.background
                })
            }
        })
        .when(disabled, |mark| mark.opacity(0.64))
        .into_any_element()
}

/// `Checkbox indeterminate`: the empty box with a dash in the text's colour.
pub fn mixed_checkbox(disabled: bool, theme: &Theme) -> AnyElement {
    div()
        .relative()
        .child(checkbox(false, disabled, theme))
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .when(disabled, |mark| mark.opacity(0.64))
                .child(icon("checkbox-minus", dp(12.), theme.foreground)),
        )
        .into_any_element()
}

fn xs_text(text: impl Into<SharedString>, color: gpui_kit::Hsla) -> gpui_kit::Div {
    div()
        .text_xs()
        .line_height(dp(16.))
        .text_color(color)
        .child(text.into())
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let busy = view.scratch.contains_key(BUSY);
    let delegatable = held_scopes(view, cx);
    let picks = picked(view);
    let chosen = selected(view, cx);
    let fresh = !view.inputs.contains_key(LABEL);
    let label_field = dialogs::input(
        view,
        LABEL,
        t("e.g. Living room iPad"),
        false,
        busy,
        theme,
        window,
        cx,
    );
    if fresh && let Some(state) = view.inputs.get(LABEL).cloned() {
        state.update(cx, |state, cx| state.focus(window, cx));
        view.field_subscriptions.push(cx.subscribe_in(
            &state,
            window,
            |this, _, event: &gpui_kit::component::input::InputEvent, _, cx| {
                if matches!(
                    event,
                    gpui_kit::component::input::InputEvent::PressEnter { .. }
                ) {
                    create(this, cx);
                }
            },
        ));
    }
    let preset = |id: &'static str, label: &'static str, scopes: &'static [&'static str]| {
        let delegatable = delegatable.clone();
        widgets::outline_button(id, None, label, true, theme)
            .when(busy, |button| button.opacity(0.64))
            .when(!busy, |button| {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    set_picked(
                        this,
                        scopes
                            .iter()
                            .filter(|scope| delegatable.iter().any(|held| held == *scope))
                            .map(|scope| (*scope).to_owned())
                            .collect(),
                    );
                    cx.notify();
                }))
            })
    };
    let terminal_selected = chosen.iter().any(|scope| scope == "terminal:operate");
    let relay_admin_selected = chosen.iter().any(|scope| scope == "relay:configure");
    let divider = widgets::fade(theme.border, 0.6);
    let hover = widgets::fade(theme.muted, 0.4);
    let options = SCOPES
        .iter()
        .filter(|(scope, _, _)| delegatable.iter().any(|held| held == scope))
        .enumerate()
        .map(|(index, (scope, title, description))| {
            let (title, description) = (t(title), t(description));
            let checked = picks.iter().any(|pick| pick == scope);
            let warning = match *scope {
                "terminal:operate" if terminal_selected => Some(
                    t("Terminal commands can read or change files within the server account’s permissions."),
                ),
                "relay:configure" if relay_admin_selected => {
                    Some(t("This client can change who can issue pairing credentials."))
                }
                _ => None,
            };
            div()
                .id(SharedString::from(format!("pairing-scope-{scope}")))
                .flex()
                .items_start()
                .gap_3()
                .px_3()
                .py(dp(10.))
                .when(index > 0, |row| row.border_t_1().border_color(divider))
                .when(!busy, |row| {
                    row.cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let next = toggle(&picked(this), scope, !checked);
                            set_picked(this, next);
                            cx.notify();
                        }))
                })
                .child(div().mt(dp(2.)).child(checkbox(checked, busy, theme)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            xs_text(title, theme.foreground).font_weight(FontWeight::MEDIUM),
                        )
                        .child(
                            div()
                                .text_xs()
                                .line_height(dp(16.5))
                                .text_color(theme.muted_foreground)
                                .child(description),
                        )
                        .children(warning.map(|text| xs_text(text, theme.warning_foreground))),
                )
        });
    let note = if chosen.is_empty() {
        Some(xs_text(
            t("Select at least one permission."),
            theme.destructive,
        ))
    } else if chosen.iter().any(|scope| scope == "access:write") {
        Some(xs_text(
            t("This client can create or revoke access for other devices."),
            theme.warning_foreground,
        ))
    } else {
        None
    };
    let permissions = div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            xs_text(t("Permissions"), theme.foreground)
                                .font_weight(FontWeight::MEDIUM),
                        )
                        .child(xs_text(
                            t("Limit what the paired client can do."),
                            theme.muted_foreground,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(preset("pairing-read-only", t("Read only"), &READ_ONLY))
                        .child(preset(
                            "pairing-standard",
                            crate::i18n::meaning(0xd8b7_199e_db36_4a4e, "Standard"),
                            &STANDARD,
                        )),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .rounded(radius())
                .border_1()
                .border_color(theme.input)
                .bg(widgets::fade(theme.muted, 0.25))
                .overflow_hidden()
                .children(options),
        )
        .children(note);
    let header = wizard::header(
        "Create pairing link",
        Some(
            div()
                .child(
                    t("Generate a one-time link that another device can use to pair with this backend as an authorized client."),
                )
                .into_any_element(),
        ),
        None,
        theme,
    );
    let panel = div()
        .id("pairing-link-panel")
        .flex_shrink(1.)
        .min_h_0()
        .overflow_y_scroll()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_4()
                .px_6()
                .pt_1()
                .pb_1()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(dp(6.))
                        .child(
                            xs_text(t("Client label (optional)"), theme.foreground)
                                .font_weight(FontWeight::MEDIUM),
                        )
                        .child(label_field),
                )
                .child(permissions),
        )
        .into_any_element();
    let can_create = !busy && !chosen.is_empty();
    let footer = wizard::footer(vec![
        dialogs::button("pairing-cancel", t("Cancel"), false, busy, theme)
            .when(!busy, |button| {
                button.on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
            })
            .into_any_element(),
        dialogs::button(
            "pairing-create",
            if busy {
                t("Creating…")
            } else {
                t("Create link")
            },
            true,
            !can_create,
            theme,
        )
        .when(can_create, |button| {
            button.on_click(cx.listener(|this, _, _, cx| create(this, cx)))
        })
        .into_any_element(),
    ]);
    wizard::card(
        "pairing-link-dialog",
        448.,
        vec![header, panel, footer],
        theme,
        cx,
    )
}

#[cfg(test)]
mod tests {
    use super::toggle;

    fn owned(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn terminal_input_brings_and_loses_terminal_output() {
        assert_eq!(
            toggle(&owned(&["orchestration:read"]), "terminal:operate", true),
            owned(&["orchestration:read", "terminal:operate", "terminal:read"])
        );
        assert_eq!(
            toggle(
                &owned(&["terminal:read", "terminal:operate", "access:read"]),
                "terminal:read",
                false
            ),
            owned(&["access:read"])
        );
        assert_eq!(
            toggle(
                &owned(&["terminal:read", "terminal:operate"]),
                "terminal:operate",
                false
            ),
            owned(&["terminal:read"])
        );
    }
}
