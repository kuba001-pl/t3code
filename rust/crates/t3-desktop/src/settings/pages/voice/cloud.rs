//! Hosted transcription (`CloudVoiceConfiguration.tsx`, `OpenRouterSignIn.tsx`): the dialog that
//! allows a provider and keeps its key on a machine, and the OpenRouter model.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Focusable as _, InteractiveElement as _, IntoElement as _, KeyDownEvent,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Task, Window, div,
};
use serde_json::{Value, json};
use t3_client::voice::{Endpoint, SHORT};

use super::super::combobox::{Combobox, field_width};
use super::super::{dialogs, wizard};
use super::provider_mark;
use crate::i18n::{around, meaning, t};
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets::{self, Row};
use crate::theme::Theme;
use crate::voice;
use crate::voice::consent::{self, Choice, Destination};

pub const DIALOG: &str = "voice-cloud";
const KEY: &str = "dialog-voice-key";
const CODE: &str = "dialog-voice-code";
/// `DEFAULT_OPENROUTER_TRANSCRIPTION_MODEL`.
const MODEL: &str = "openai/whisper-large-v3-turbo";

#[derive(Default)]
enum Read {
    #[default]
    Loading,
    Failed,
    Ready(Value),
}

enum SignIn {
    Idle,
    Starting,
    /// OpenRouter comes back to the machine by itself.
    Waiting(String),
    /// OpenRouter shows a code to paste here.
    Code(String),
}

pub struct Dialog {
    provider: String,
    environment: String,
    /// The provider is to read replies aloud (`ReadAloudKeyDialog`) rather than to transcribe.
    pub reads: bool,
    keys: Read,
    load: Option<Task<()>>,
    removes: bool,
    save: Option<Task<()>>,
    error: Option<&'static str>,
    sign_in: SignIn,
    sign_error: Option<String>,
    step: Option<Task<()>>,
    /// The field that took the focus when it came up.
    focused: Option<&'static str>,
}

impl Dialog {
    pub fn is_busy(&self) -> bool {
        self.save.is_some()
    }

    /// Transcribes through OpenRouter, where a model is chosen too.
    fn is_routed(&self) -> bool {
        self.signs_in() && !self.reads
    }

    fn signs_in(&self) -> bool {
        self.provider == "openrouter"
    }
}

/// `CloudSpeechApiKey`: printable, without spaces, and no address or reference.
fn is_key(text: &str) -> bool {
    let has_scheme = text.split_once("://").is_some_and(|(scheme, _)| {
        let rest = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-');
        scheme.starts_with(|c: char| c.is_ascii_alphabetic()) && scheme.chars().all(rest)
    });
    let printable = text.bytes().all(|byte| byte.is_ascii_graphic());
    !text.is_empty() && text.len() <= 4096 && printable && !has_scheme
}

/// How to reach the machine, if this app may use it.
fn endpoint(
    view: &SettingsView,
    environment: &str,
    cx: &Context<SettingsView>,
) -> Option<Endpoint> {
    let machine = view.host.read(cx).machine_by_id(environment)?;
    voice::endpoint(machine).filter(|_| machine.may_operate())
}

pub fn open(
    view: &mut SettingsView,
    provider: String,
    environment: String,
    reads: bool,
    cx: &mut Context<SettingsView>,
) {
    view.voice.cloud = Some(Dialog {
        provider,
        environment,
        reads,
        keys: Read::Loading,
        load: None,
        removes: false,
        save: None,
        error: None,
        sign_in: SignIn::Idle,
        sign_error: None,
        step: None,
        focused: None,
    });
    wizard::open(view, DIALOG, cx);
}

fn read_keys(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let Some(environment) = view.voice.cloud.as_ref().map(|d| d.environment.clone()) else {
        return;
    };
    let Some(endpoint) = endpoint(view, &environment, cx) else {
        return;
    };
    let load = cx.spawn(async move |this, cx| {
        let path = "/api/voice/cloud/keys".to_owned();
        let answer = voice::call(endpoint, path, None, SHORT).await;
        let _ = this.update(cx, |this, cx| {
            if let Some(dialog) = &mut this.voice.cloud {
                dialog.keys = answer.map_or(Read::Failed, Read::Ready);
                cx.notify();
            }
        });
    });
    if let Some(dialog) = &mut view.voice.cloud {
        dialog.keys = Read::Loading;
        dialog.load = Some(load);
    }
}

/// The model an OpenRouter grant names.
fn granted_model(cx: &gpui_kit::App) -> Option<String> {
    let Choice::Granted(grant) = consent::audio(cx) else {
        return None;
    };
    match grant.destination {
        Destination::Cloud { model, .. } => model,
        Destination::Environment { .. } => None,
    }
}

fn is_active(dialog: &Dialog, cx: &gpui_kit::App) -> bool {
    if dialog.reads {
        let settings = crate::read_aloud::Settings::read(cx);
        return settings.provider == dialog.provider
            && settings.environment.as_deref() == Some(&dialog.environment);
    }
    let Choice::Granted(grant) = consent::audio(cx) else {
        return false;
    };
    matches!(&grant.destination, Destination::Cloud { provider, environment_id, .. }
        if *provider == dialog.provider && *environment_id == dialog.environment)
}

fn destination(dialog: &Dialog, cx: &gpui_kit::App) -> Destination {
    let model = dialog.is_routed().then(|| {
        let kept = granted_model(cx).filter(|_| is_active(dialog, cx));
        kept.unwrap_or_else(|| MODEL.to_owned())
    });
    Destination::Cloud {
        environment_id: dialog.environment.clone(),
        provider: dialog.provider.clone(),
        model,
    }
}

fn enable(view: &SettingsView, cx: &mut Context<SettingsView>) {
    let Some(dialog) = &view.voice.cloud else {
        return;
    };
    if dialog.reads {
        let (provider, environment) = (dialog.provider.clone(), dialog.environment.clone());
        super::read_aloud::choose(&provider, Some(&environment), cx);
    } else {
        consent::choose(Some(destination(dialog, cx)), cx);
    }
}

/// Saves the key, or with `None` removes it; `enables` allows the provider once it is saved.
fn save_key(
    view: &mut SettingsView,
    key: Option<String>,
    enables: bool,
    cx: &mut Context<SettingsView>,
) {
    let Some(dialog) = view.voice.cloud.as_ref().filter(|dialog| !dialog.is_busy()) else {
        return;
    };
    let Some(endpoint) = endpoint(view, &dialog.environment, cx) else {
        return;
    };
    let path = format!("/api/voice/cloud/{}/key", dialog.provider);
    let reads = dialog.reads;
    let grant = destination(dialog, cx);
    let grant = (enables && !reads).then(|| consent::propose(grant, cx));
    let save = cx.spawn(async move |this, cx| {
        let answer = voice::call(endpoint, path, Some(json!({"key": key})), SHORT).await;
        let _ = this.update(cx, |this, cx| {
            let Some(dialog) = &mut this.voice.cloud else {
                return;
            };
            dialog.save = None;
            if answer.is_ok() {
                if let Some(grant) = grant {
                    consent::confirm(&grant, cx);
                } else if enables {
                    enable(this, cx);
                }
                wizard::close(this, cx);
            } else {
                dialog.error = Some(t(
                    "Couldn’t save this change. Check your connection and try again.",
                ));
            }
            cx.notify();
        });
    });
    if let Some(dialog) = &mut view.voice.cloud {
        dialog.error = None;
        dialog.save = Some(save);
    }
    cx.notify();
}

fn start_sign_in(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let Some(environment) = view.voice.cloud.as_ref().map(|d| d.environment.clone()) else {
        return;
    };
    let Some(endpoint) = endpoint(view, &environment, cx) else {
        return;
    };
    // OpenRouter returns to the machine when it can reach it: over https, or on this computer.
    let callback = endpoint
        .base
        .join("/api/voice/cloud/openrouter/callback")
        .ok()
        .filter(|url| url.scheme() == "https" || url.host_str() == Some("localhost"));
    let pastes = callback.is_none();
    let step = cx.spawn(async move |this, cx| {
        let path = "/api/voice/cloud/openrouter/sign-in".to_owned();
        let body = json!({"callbackUrl": callback.map(String::from)});
        let answer = voice::call(endpoint, path, Some(body), SHORT).await;
        let _ = this.update(cx, |this, cx| {
            let Some(dialog) = &mut this.voice.cloud else {
                return;
            };
            let answer = answer.unwrap_or_default();
            let (url, state) = (&answer["authorizationUrl"], &answer["state"]);
            if let (Some(url), Some(state)) = (url.as_str(), state.as_str()) {
                dialog.sign_in = if pastes {
                    SignIn::Code(state.to_owned())
                } else {
                    SignIn::Waiting(state.to_owned())
                };
                cx.open_url(url);
            } else {
                dialog.sign_error =
                    Some(t("Couldn’t start signing in with OpenRouter. Try again.").into());
                dialog.sign_in = SignIn::Idle;
            }
            cx.notify();
        });
    });
    if let Some(dialog) = &mut view.voice.cloud {
        dialog.sign_error = None;
        dialog.sign_in = SignIn::Starting;
        dialog.step = Some(step);
    }
    cx.notify();
}

fn signed_in(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let active = view.voice.cloud.as_ref().is_some_and(|d| is_active(d, cx));
    if !active {
        enable(view, cx);
    }
    wizard::close(view, cx);
}

/// The window came back: OpenRouter may have finished in the browser by now.
pub fn window_shown(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let Some(Dialog {
        sign_in: SignIn::Waiting(state),
        environment,
        ..
    }) = &view.voice.cloud
    else {
        return;
    };
    let (state, environment) = (state.clone(), environment.clone());
    let Some(endpoint) = endpoint(view, &environment, cx) else {
        return;
    };
    let step = cx.spawn(async move |this, cx| {
        let path = "/api/voice/cloud/openrouter/sign-in/status".to_owned();
        let answer = voice::call(endpoint, path, Some(json!({"state": state})), SHORT).await;
        // Asked again the next time the window comes back.
        let Ok(answer) = answer else { return };
        let _ = this.update(cx, |this, cx| {
            let error = match answer["status"].as_str() {
                Some("signed-in") => return signed_in(this, cx),
                Some("pending") => return,
                Some("rejected") => t("OpenRouter didn’t accept this sign-in. Sign in again."),
                Some("unavailable") => t("Couldn’t reach OpenRouter. Try again."),
                _ => t("This OpenRouter sign-in expired. Sign in again."),
            };
            if let Some(dialog) = &mut this.voice.cloud {
                dialog.sign_error = Some(error.into());
                dialog.sign_in = SignIn::Idle;
                cx.notify();
            }
        });
    });
    if let Some(dialog) = &mut view.voice.cloud {
        dialog.step = Some(step);
    }
}

fn finish_sign_in(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let code = dialogs::text(view, CODE).trim().to_owned();
    let Some(Dialog {
        sign_in: SignIn::Code(state),
        environment,
        ..
    }) = &view.voice.cloud
    else {
        return;
    };
    let (state, environment) = (state.clone(), environment.clone());
    let Some(endpoint) = endpoint(view, &environment, cx).filter(|_| !code.is_empty()) else {
        return;
    };
    let step = cx.spawn(async move |this, cx| {
        let path = "/api/voice/cloud/openrouter/sign-in/code".to_owned();
        let body = json!({"state": state, "code": code});
        let answer = voice::call(endpoint, path, Some(body), SHORT).await;
        let _ = this.update(cx, |this, cx| match answer {
            Ok(_) => signed_in(this, cx),
            Err(error) => {
                if let Some(dialog) = &mut this.voice.cloud {
                    let said = error.to_string();
                    let refused = t("OpenRouter didn’t accept this code. Sign in again.");
                    let said = if said.is_empty() {
                        refused.into()
                    } else {
                        said
                    };
                    dialog.sign_error = Some(said);
                    cx.notify();
                }
            }
        });
    });
    if let Some(dialog) = &mut view.voice.cloud {
        dialog.sign_error = None;
        dialog.step = Some(step);
    }
    cx.notify();
}

fn words(text: impl gpui_kit::IntoElement, muted: bool, theme: &Theme) -> gpui_kit::Div {
    div()
        .text_sm()
        .line_height(dp(20.))
        .text_color(if muted {
            theme.muted_foreground
        } else {
            theme.foreground
        })
        .child(text)
}

fn alarm(text: impl gpui_kit::IntoElement, theme: &Theme) -> gpui_kit::Div {
    words(text, false, theme).text_color(theme.destructive)
}

/// Puts the focus into a field the first time it is shown (`autoFocus`).
fn focus_once(
    view: &mut SettingsView,
    field: &'static str,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) {
    let input = view.inputs.get(field).cloned();
    if let Some(dialog) = &mut view.voice.cloud
        && dialog.focused != Some(field)
        && let Some(input) = input
    {
        dialog.focused = Some(field);
        let focus = input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    }
}

fn sign_in(
    view: &mut SettingsView,
    busy: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let Some(dialog) = &view.voice.cloud else {
        return div().into_any_element();
    };
    let error = dialog.sign_error.clone().map(|error| alarm(error, theme));
    let rule = || div().h(gpui_kit::px(1.)).flex_1().bg(theme.border);
    let divider = div()
        .flex()
        .items_center()
        .gap_3()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(rule())
        .child(t("or paste an API key"))
        .child(rule());
    let waits = matches!(dialog.sign_in, SignIn::Waiting(_));
    let starts = matches!(dialog.sign_in, SignIn::Starting);
    if matches!(dialog.sign_in, SignIn::Code(_)) {
        let field = dialogs::input(view, CODE, "", false, busy, theme, window, cx);
        focus_once(view, CODE, window, cx);
        let ready = !busy && !dialogs::text(view, CODE).trim().is_empty();
        let finish = dialogs::button("voice-sign-in-finish", t("Finish"), false, !ready, theme)
            .when(ready, |button| {
                button.on_click(cx.listener(|this, _, _, cx| finish_sign_in(this, cx)))
            });
        let row = div()
            .flex()
            .gap_2()
            .child(div().flex_1().min_w_0().child(field))
            .child(finish);
        return div()
            .flex()
            .flex_col()
            .gap_2()
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "enter" {
                    cx.stop_propagation();
                    finish_sign_in(this, cx);
                }
            }))
            .child(dialogs::labeled(
                t("Code from OpenRouter"),
                row.into_any_element(),
                theme,
            ))
            .children(error)
            .child(divider)
            .into_any_element();
    }
    let label = if waits {
        t("Sign in again")
    } else {
        t("Sign in with OpenRouter")
    };
    let mark = provider_mark("openrouter", theme);
    let button = widgets::outline_button_with("voice-sign-in", Some(mark), label, false, theme);
    let button = widgets::full_size(button);
    let button = if busy || starts {
        button.opacity(0.64).cursor_default()
    } else {
        button.on_click(cx.listener(|this, _, _, cx| start_sign_in(this, cx)))
    };
    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x_3()
                .gap_y(dp(6.))
                .child(button)
                .when(waits, |row| {
                    let text = t("Finish signing in on OpenRouter, then come back here.");
                    row.child(words(text, true, theme))
                }),
        )
        .children(error)
        .child(divider)
        .into_any_element()
}

/// What the dialog knows when it is drawn.
struct Facts {
    label: String,
    active: bool,
    routed: bool,
    signs_in: bool,
    reads: bool,
    connected: bool,
    manages: bool,
    saved: Option<bool>,
    edits: bool,
}

fn facts(view: &SettingsView, dialog: &Dialog, cx: &Context<SettingsView>) -> Facts {
    let machine = view.host.read(cx).machine_by_id(&dialog.environment);
    let (active, routed) = (is_active(dialog, cx), dialog.is_routed());
    let manages = machine.is_some_and(|machine| machine.may("settings:write"));
    let saved = match &dialog.keys {
        Read::Ready(keys) => keys[&dialog.provider].as_bool(),
        Read::Loading | Read::Failed => None,
    };
    Facts {
        label: machine.map_or_else(String::new, |m| m.environment_label().to_owned()),
        active,
        routed,
        signs_in: dialog.signs_in(),
        reads: dialog.reads,
        connected: endpoint(view, &dialog.environment, cx).is_some(),
        manages,
        saved,
        edits: manages && saved.is_some_and(|saved| routed || active || !saved),
    }
}

fn can_submit(facts: &Facts, draft: &str) -> bool {
    if facts.routed && draft.is_empty() {
        !facts.active && facts.saved == Some(true)
    } else {
        is_key(draft)
    }
}

fn submit(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let Some(dialog) = view.voice.cloud.as_ref().filter(|dialog| !dialog.is_busy()) else {
        return;
    };
    let facts = facts(view, dialog, cx);
    let draft = dialogs::text(view, KEY).trim().to_owned();
    if dialog.removes || facts.saved.is_none() || !can_submit(&facts, &draft) {
        return;
    }
    if !draft.is_empty() {
        return save_key(view, Some(draft), !facts.active, cx);
    }
    enable(view, cx);
    wizard::close(view, cx);
}

fn key_field(
    view: &mut SettingsView,
    facts: &Facts,
    busy: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let hint = if facts.saved == Some(true) {
        t("Stored secret, enter a new value to replace")
    } else {
        t("Enter API key")
    };
    let field = dialogs::input(view, KEY, hint, true, busy, theme, window, cx);
    if !facts.routed {
        focus_once(view, KEY, window, cx);
    }
    let draft = dialogs::text(view, KEY).trim().to_owned();
    let note = if !draft.is_empty() && !is_key(&draft) {
        Some(t("Enter an API key, not a URL or secret reference."))
    } else if facts.active && !facts.routed {
        Some(if facts.reads {
            t("Updating the key keeps read aloud on.")
        } else {
            t("Updating the key keeps dictation enabled.")
        })
    } else if facts.routed && facts.saved == Some(true) {
        Some(t("Leave blank to keep the saved key."))
    } else {
        None
    };
    // With sign-in offered, its divider names the key field instead.
    let field = if facts.signs_in {
        field
    } else {
        // `grid gap-2`.
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .line_height(dp(16.))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(t("API key")),
            )
            .child(field)
            .into_any_element()
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
            if event.keystroke.key == "enter" {
                cx.stop_propagation();
                submit(this, cx);
            }
        }))
        .child(field)
        .children(note.map(|note| words(note, true, theme)))
        .into_any_element()
}

fn body(
    view: &mut SettingsView,
    facts: &Facts,
    busy: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let label = &facts.label;
    let failed = (view.voice.cloud.as_ref()).is_some_and(|d| matches!(d.keys, Read::Failed));
    let answered = (view.voice.cloud.as_ref()).is_some_and(|d| matches!(d.keys, Read::Ready(_)));
    let text = |text: String| words(text, false, theme).into_any_element();
    if !facts.connected {
        return text(if facts.reads {
            tr!("Connect to {} to continue.", _ = label)
        } else {
            tr!(
                "Connect to {} with dictation access to continue.",
                _ = label
            )
        });
    }
    let Some(saved) = facts.saved else {
        return if failed {
            let label = t("Retry loading API key");
            widgets::outline_button("voice-cloud-retry", None, label, false, theme)
                .on_click(cx.listener(|this, _, _, cx| {
                    read_keys(this, cx);
                    cx.notify();
                }))
                .into_any_element()
        } else if facts.routed && answered {
            text(tr!("Update {} to use OpenRouter dictation.", _ = label))
        } else {
            text(t("Checking for an API key…").into())
        };
    };
    if !facts.edits && !saved {
        return text(tr!(
            "Ask an administrator on {} to add an API key.",
            _ = label
        ));
    }
    if !facts.edits {
        let note = if facts.routed || facts.reads {
            tr!(
                "Uses the API key saved on {}. This choice applies only to this device.",
                _ = label
            )
        } else {
            t("This choice applies only to this device. Choose Off to stop sharing.").to_owned()
        };
        return words(note, true, theme).into_any_element();
    }
    let ways = facts
        .signs_in
        .then(|| sign_in(view, busy, theme, window, cx));
    div()
        .flex()
        .flex_col()
        .gap(dp(if facts.reads { 16. } else { 8. }))
        .children(ways)
        .child(key_field(view, facts, busy, theme, window, cx))
        .into_any_element()
}

fn disclosure(provider: &str, environment: &str) -> String {
    if provider == "openrouter" {
        tr!(
            "After you stop, {environment} sends the recording to OpenRouter. OpenRouter chooses who runs your model. T3 requests zero data retention; your OpenRouter account may allow safety retention.",
            environment
        )
    } else {
        tr!(
            "After you stop, {environment} sends your recording and vocabulary hints, including project names, to {provider}.",
            environment,
            provider = voice::cloud_name(provider)
        )
    }
}

pub fn dialog(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let dialog = view.voice.cloud.as_ref()?;
    if dialog.load.is_none() {
        read_keys(view, cx);
    }
    let dialog = view.voice.cloud.as_ref()?;
    let facts = facts(view, dialog, cx);
    let (busy, removes) = (dialog.is_busy(), dialog.removes);
    let provider = dialog.provider.clone();
    let error = dialog.error;
    let (name, company) = (voice::cloud_label(&provider), voice::cloud_name(&provider));
    let reads = facts.reads;
    let heading = if removes {
        tr!("Remove the {company} key?", company)
    } else if facts.active {
        tr!("Manage {company} key", company)
    } else if reads {
        tr!("Read replies aloud with {name}?", name)
    } else {
        tr!("Use {name} for dictation?", name)
    };
    let description = if reads {
        let place = &facts.label;
        let pieces = if removes {
            tr_pieces!(
                "Everyone using {} for dictation or read aloud on {} will lose access.",
                _ = company,
                _ = place
            )
        } else {
            tr_pieces!(
                "Replies you play are sent to {} through {}, which bills its API key. The key is shared with dictation.",
                _ = company,
                _ = place
            )
        };
        let [before, strong, after] = around(pieces);
        let range = before.len()..before.len() + strong.len();
        let style = gpui_kit::HighlightStyle {
            color: Some(theme.foreground),
            font_weight: Some(gpui_kit::FontWeight::MEDIUM),
            ..Default::default()
        };
        gpui_kit::StyledText::new(format!("{before}{strong}{after}"))
            .with_highlights([(range, style)])
            .into_any_element()
    } else if removes {
        tr!(
            "Everyone using {name} for dictation on {environment} will lose access.",
            name,
            environment = facts.label
        )
        .into_any_element()
    } else if facts.active && !facts.routed {
        tr!(
            "Anyone with dictation access to {environment} can use this API key.",
            environment = facts.label
        )
        .into_any_element()
    } else {
        disclosure(&provider, &facts.label).into_any_element()
    };
    let mut content = vec![wizard::header(&heading, Some(description), None, theme)];
    if !removes {
        let body = body(view, &facts, busy, theme, window, cx);
        content.push(div().px_6().pt_1().pb_1().child(body).into_any_element());
    }
    content.extend(error.map(|error| alarm(error, theme).px_6().into_any_element()));
    let draft = dialogs::text(view, KEY).trim().to_owned();
    let saved = facts.saved == Some(true);
    let mut buttons = Vec::new();
    if facts.connected && facts.manages && saved && (facts.active || facts.routed) && !removes {
        let button = widgets::ghost_button(
            "voice-key-remove",
            None,
            Some(t("Remove key…").into()),
            28.,
            theme,
        );
        let button = button.px(dp(10.)).text_sm().line_height(dp(20.));
        let button = if busy {
            button.opacity(0.64).cursor_default()
        } else {
            button.on_click(cx.listener(|this, _, _, cx| {
                if let Some(dialog) = &mut this.voice.cloud {
                    dialog.removes = true;
                    cx.notify();
                }
            }))
        };
        buttons.push(div().mr_auto().child(button).into_any_element());
    }
    let cancel = widgets::outline_button("voice-cloud-cancel", None, t("Cancel"), false, theme);
    buttons.push(if busy {
        cancel.opacity(0.64).cursor_default().into_any_element()
    } else {
        cancel
            .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
            .into_any_element()
    });
    if facts.connected && removes {
        let ink = gpui_kit::white();
        let button = wizard::primary_button("voice-key-gone", t("Remove key"), busy, theme)
            .bg(theme.destructive)
            .hover({
                let fill = widgets::fade(theme.destructive, 0.9);
                move |style| style.bg(fill)
            })
            .text_color(ink)
            .when(!busy, |button| {
                button.on_click(cx.listener(|this, _, _, cx| save_key(this, None, false, cx)))
            });
        buttons.push(button.into_any_element());
    } else if facts.connected
        && let Some(is_saved) = facts.saved
    {
        let label = match (facts.routed, facts.active) {
            (true, true) => Some(meaning(0x6e7f_a052_106b_dfa7, "Save").to_owned()),
            (false, true) => Some(t("Save key").to_owned()),
            _ if facts.edits => Some(t("Save and enable").to_owned()),
            (true, false) if is_saved => Some(t("Save and enable").to_owned()),
            (false, false) if is_saved => Some(tr!("Use {}", _ = name)),
            _ => None,
        };
        // A saved key of a fixed provider is used as it is.
        let ready = !busy && (can_submit(&facts, &draft) || !facts.edits && is_saved);
        let shown = label.filter(|_| facts.edits || is_saved && !(facts.active && !facts.routed));
        if let Some(label) = shown {
            let button = wizard::primary_button("voice-cloud-save", label, !ready, theme);
            let button = button.when(ready, |button| {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    if is_saved && dialogs::text(this, KEY).trim().is_empty() {
                        enable(this, cx);
                        wizard::close(this, cx);
                    } else {
                        submit(this, cx);
                    }
                }))
            });
            buttons.push(button.into_any_element());
        }
    }
    content.push(wizard::footer(buttons));
    Some(if busy {
        wizard::alert_card(DIALOG, 448., content, theme).into_any_element()
    } else {
        wizard::card(DIALOG, 448., content, theme, cx)
    })
}

/// The transcription models of OpenRouter, as a machine lists them.
#[derive(Default)]
pub struct Models {
    endpoint: Option<Endpoint>,
    read: Read,
    load: Option<Task<()>>,
}

fn read_models(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let Some(endpoint) = view.voice.openrouter.endpoint.clone() else {
        return;
    };
    view.voice.openrouter.read = Read::Loading;
    view.voice.openrouter.load = Some(cx.spawn(async move |this, cx| {
        let path = "/api/voice/cloud/openrouter/models".to_owned();
        let answer = voice::call(endpoint, path, None, SHORT).await;
        let _ = this.update(cx, |this, cx| {
            this.voice.openrouter.read = answer.map_or(Read::Failed, Read::Ready);
            cx.notify();
        });
    }));
}

/// `OpenRouterDictationModel`.
pub fn model_row(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let Choice::Granted(grant) = consent::audio(cx) else {
        return div().into_any_element();
    };
    let environment = grant.destination.environment_id().to_owned();
    let endpoint = endpoint(view, &environment, cx);
    if view.voice.openrouter.endpoint != endpoint {
        view.voice.openrouter.endpoint = endpoint;
        read_models(view, cx);
    }
    let model = granted_model(cx).unwrap_or_else(|| MODEL.to_owned());
    let models = match &view.voice.openrouter.read {
        Read::Ready(answer) => answer["models"].as_array().cloned(),
        _ => None,
    };
    let control = if let Some(models) = models {
        let listed = models.iter().any(|entry| entry["id"] == *model);
        let field = Combobox {
            id: "voice-cloud-model",
            entries: &models,
            value: &model,
            hint: t("Search transcription models"),
            empty: t("No transcription model matches."),
            shows_ids: true,
        };
        let current = model.clone();
        let field = field.render(view, theme, window, cx, move |_, next, cx| {
            if !next.is_empty() && next != current {
                let to = Destination::Cloud {
                    environment_id: environment.clone(),
                    provider: "openrouter".into(),
                    model: Some(next),
                };
                consent::choose(Some(to), cx);
            }
        });
        let under = if listed {
            div()
                .truncate()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(model)
        } else {
            alarm(
                tr!(
                    "OpenRouter no longer lists {}. Dictation stays off until you choose another model.",
                    _ = model
                ),
                theme,
            )
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(field)
            .child(under)
            .into_any_element()
    } else if matches!(view.voice.openrouter.read, Read::Failed) {
        let label = t("Retry loading models");
        widgets::outline_button("voice-cloud-models-retry", None, label, false, theme)
            .on_click(cx.listener(|this, _, _, cx| {
                read_models(this, cx);
                cx.notify();
            }))
            .into_any_element()
    } else {
        words(t("Loading transcription models…"), true, theme).into_any_element()
    };
    Row::new(meaning(0x466f_edec_e1f4_82ae, "Model"))
        .description(t("The OpenRouter model that transcribes your dictation."))
        .control(div().w(dp(field_width())).child(control))
        .render(theme)
}

#[cfg(test)]
mod tests {
    use super::is_key;

    #[test]
    fn addresses_and_references_are_no_keys() {
        assert!(is_key("sk-or-v1-0a:b//c"));
        for text in ["", "a b", "op://vault/key", "https://x.y", "kľúč"] {
            assert!(!is_key(text), "{text}");
        }
    }
}
