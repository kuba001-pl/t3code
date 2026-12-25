//! "Set up voice input" (`VoiceInputSetup.tsx`): the first model, then the microphone.

use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, deferred, div, px, relative,
};
use serde_json::{Value, json};

use super::{Voice, consent::order, microphones, save_microphones, text};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::SessionHandle;
use crate::settings::pages::wizard;
use crate::settings::widgets::{self, fade};
use crate::theme::{Theme, radius};
use crate::ui::{Tipped as _, icon, theme};

/// How often the list of microphones follows what is plugged in.
const LOOK: Duration = Duration::from_secs(2);

pub struct SetupDialog {
    voice: Entity<Voice>,
    devices: Vec<Value>,
    listing: Option<Task<()>>,
    /// The first list is still on its way.
    loading: bool,
    failed: bool,
    menu: Option<usize>,
    /// Whether it was open, and what had the focus before.
    open: bool,
    restore: Option<gpui_kit::FocusHandle>,
    _follow: Subscription,
}

impl SetupDialog {
    pub fn new(voice: Entity<Voice>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let follow = cx.observe_in(&voice, window, |this: &mut Self, _, window, cx| {
            let setup = this.voice.read(cx).setup().filter(|setup| setup.open);
            let (open, picks) = (setup.is_some(), setup.is_some_and(|s| s.step == 1));
            if open && !this.open {
                this.restore = window.focused(cx);
            } else if !open
                && this.open
                && let Some(focus) = this.restore.take()
            {
                window.focus(&focus, cx);
            }
            this.open = open;
            if picks && this.listing.is_none() {
                this.list(cx);
            } else if !picks {
                this.listing = None;
                this.menu = None;
            }
            cx.notify();
        });
        Self {
            voice,
            devices: Vec::new(),
            listing: None,
            loading: false,
            failed: false,
            menu: None,
            open: false,
            restore: None,
            _follow: follow,
        }
    }

    /// Follows the microphones while the second step is on screen.
    fn list(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.listing = Some(cx.spawn(async move |this, cx| {
            loop {
                let devices = super::list_microphones(cx).await;
                let shown = this.update(cx, |this, cx| {
                    let failed = devices.is_none();
                    let devices = devices.unwrap_or_else(|| this.devices.clone());
                    if this.loading || this.failed != failed || this.devices != devices {
                        (this.loading, this.failed, this.devices) = (false, failed, devices);
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    return;
                }
                cx.background_executor().timer(LOOK).await;
            }
        }));
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.menu = None;
        self.voice.update(cx, |voice, cx| voice.close_setup(cx));
    }

    fn leave_for(&mut self, page: &'static str, cx: &mut Context<Self>) {
        self.close(cx);
        super::ui::open_settings(page, cx);
    }

    /// The menu's rows: System default, then the saved one that is unplugged, then the rest.
    fn rows(&self, cx: &Context<Self>) -> (Vec<(Value, SharedString)>, usize) {
        let order = microphones(cx);
        let chosen = order::preferred(&order, &self.devices);
        let chosen = chosen.map(order::key).unwrap_or_default();
        let system = json!({"kind": "default"});
        let mut rows = vec![(system, SharedString::from(t("System default")))];
        rows.extend(self.devices.iter().map(|device| {
            let (id, label) = (&device["deviceId"], &device["label"]);
            let entry = json!({"kind": "device", "deviceId": id, "label": label});
            (entry, label.as_str().unwrap_or_default().to_owned().into())
        }));
        let at = rows
            .iter()
            .position(|(entry, _)| order::key(entry) == chosen);
        (rows, at.unwrap_or(0))
    }

    fn pick(&mut self, index: usize, cx: &mut Context<Self>) {
        self.menu = None;
        if let Some((entry, _)) = self.rows(cx).0.into_iter().nth(index) {
            save_microphones(order::prefer(&microphones(cx), entry), cx);
        }
        cx.notify();
    }

    fn microphone(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let (rows, chosen) = self.rows(cx);
        let count = rows.len();
        let mic = icon("mic", dp(14.), theme.muted_foreground).into_any_element();
        let label = rows[chosen].1.clone();
        let loading = self.loading;
        let trigger = widgets::select_trigger("voice-setup-mic", Some(mic), label, 0., theme)
            .w_full()
            .when(loading, |trigger| trigger.opacity(0.64))
            .when(!loading, |trigger| {
                trigger
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.menu = this.menu.is_none().then_some(chosen);
                        cx.notify();
                    }))
                    .on_key_down(
                        cx.listener(move |this, event: &gpui_kit::KeyDownEvent, _, cx| {
                            let Some(at) = this.menu else {
                                return;
                            };
                            let all: Vec<usize> = (0..count).collect();
                            match event.keystroke.key.as_str() {
                                "enter" | "space" => this.pick(at, cx),
                                key => match widgets::select_step(&all, Some(at), key) {
                                    Some(next) => this.menu = Some(next),
                                    None => return,
                                },
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
            });
        let menu = self.menu.map(|lit| {
            let rows = rows.into_iter().enumerate().map(|(index, (_, label))| {
                let id = SharedString::from(format!("voice-setup-mic-{index}"));
                let picked = index == chosen;
                let row = widgets::select_item(id, None, label, picked, true, theme);
                widgets::select_row_fill(row, lit == index, picked, theme)
                    .on_click(cx.listener(move |this, _, _, cx| this.pick(index, cx)))
            });
            let popup = crate::ui::popup(theme)
                .p_1()
                .children(rows)
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.menu = None;
                    cx.notify();
                }));
            let place = div()
                .absolute()
                .top(dp(32.))
                .left_0()
                .right_0()
                .child(popup);
            deferred(place).with_priority(3)
        });
        let refresh = widgets::ghost_button("voice-setup-refresh", None, None, 28., theme)
            .child(icon("refresh-cw", dp(14.), theme.muted_foreground))
            .tip(t("Refresh microphones"))
            .when(loading, |button| button.opacity(0.64))
            .when(!loading, |button| {
                button.on_click(cx.listener(|this, _, _, cx| {
                    this.list(cx);
                    cx.notify();
                }))
            });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .child(trigger)
                            .children(menu),
                    )
                    .child(refresh),
            )
            .when(self.failed, |section| {
                section.child(
                    div()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(t(
                            "Couldn’t list microphones. The system default still works.",
                        )),
                )
            })
            .into_any_element()
    }
}

/// The model on offer, and how far its download is.
fn model_card(setup: &super::Setup, model: &Value, theme: &Theme) -> AnyElement {
    let (done, size) = setup.progress();
    let megabytes = (size / 1024. / 1024.).round();
    let named = setup.language.as_deref().filter(|_| setup.recommended);
    let note = match named {
        Some(language) => crate::tr!(
            "Recommended for {language}. Includes a 1.2 MB silence detector.",
            language = crate::i18n::language_name(language)
        ),
        None => t("Includes a 1.2 MB silence detector.").to_owned(),
    };
    let percent = model["downloaded"]
        .as_f64()
        .map(|_| text::download_percent(done, size));
    let quiet = |line: String| {
        div()
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(line)
    };
    let progress = setup.downloading.then(|| {
        let share = percent.map_or(0., |percent| percent as f32 / 100.);
        let line = match percent {
            _ if model["state"] == "verifying" => t("Verifying…").to_owned(),
            None => t("Starting download…").to_owned(),
            Some(progress) => crate::tr!("{progress}% downloaded", progress),
        };
        div()
            .flex()
            .flex_col()
            .gap(dp(6.))
            .child(
                div()
                    .h(dp(4.))
                    .overflow_hidden()
                    .rounded_full()
                    .bg(theme.muted)
                    .child(div().h_full().w(relative(share)).bg(theme.primary)),
            )
            .child(quiet(line))
    });
    div()
        .flex()
        .flex_col()
        .gap_3()
        .p(dp(12.) - px(1.))
        .rounded(radius())
        .border_1()
        .border_color(fade(theme.border, 0.7))
        .bg(fade(theme.card, 0.6))
        .child(
            div()
                .flex()
                .items_baseline()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(model["name"].as_str().unwrap_or_default().to_owned()),
                )
                .child(quiet(crate::tr!("{size} MB", size = megabytes as u64)).flex_none()),
        )
        .child(quiet(note))
        .children(progress)
        .into_any_element()
}

fn first_step(setup: &super::Setup, theme: &Theme) -> AnyElement {
    let body = match &setup.model {
        Some(model) => Some(model_card(setup, model, theme)),
        None if setup.error.is_none() => Some(
            div()
                .text_color(theme.muted_foreground)
                .child(t("Loading transcription models…"))
                .into_any_element(),
        ),
        None => None,
    };
    let error = setup.error.clone().map(|error| {
        div()
            .flex()
            .items_start()
            .gap(dp(6.))
            .text_color(theme.destructive)
            .child(
                icon("circle-alert", dp(14.), theme.destructive)
                    .mt(dp(2.))
                    .flex_none(),
            )
            .child(div().min_w_0().child(error))
    });
    div()
        .flex()
        .flex_col()
        .gap_3()
        .children(body)
        .children(error)
        .into_any_element()
}

impl Render for SetupDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = theme(cx).clone();
        let theme = &palette;
        let voice = self.voice.clone();
        let seen = voice.read(cx);
        let Some(setup) = seen.setup().filter(|setup| setup.open) else {
            return div().into_any_element();
        };
        let place = seen.place();
        let session = cx.global::<SessionHandle>().0.read(cx);
        let machine = (place.environment.as_deref()).and_then(|id| session.machine_by_id(id));
        let manages = machine.is_some_and(|machine| machine.may("settings:write"));
        let supported = seen
            .status()
            .is_some_and(|status| status["supported"] == true);
        let full = |button: gpui_kit::Stateful<gpui_kit::Div>| button.h(dp(32.)).px(dp(12.));
        let ghost = |id: &'static str, label: &'static str| {
            let button = widgets::ghost_button(id, None, Some(label.into()), 32., theme);
            button.px(dp(12.)).text_sm().line_height(dp(20.))
        };
        let (title, description, body, leading, buttons);
        if setup.step == 0 {
            title = t("Set up voice input");
            description = match machine {
                Some(machine) => crate::tr!(
                    "Download a speech model once. Your audio is transcribed on {destination}.",
                    destination = machine.environment_label()
                ),
                None => t("Download a speech model once. Your audio is transcribed on your transcription environment.").to_owned(),
            };
            body = first_step(setup, theme);
            leading = ghost(
                "voice-setup-models",
                if setup.model.is_some() {
                    t("Other models")
                } else {
                    t("Choose a model")
                },
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.leave_for("/settings/voice#speech-models", cx);
            }));
            let mut row: Vec<AnyElement> = Vec::new();
            if setup.catalog_failed {
                let label = t("Retry loading models");
                let button = full(wizard::primary_button(
                    "voice-setup-retry",
                    label,
                    false,
                    theme,
                ));
                row.push(
                    widgets::tabbed(button, theme)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.voice.update(cx, |voice, cx| voice.retry_catalog(cx));
                        }))
                        .into_any_element(),
                );
            }
            if setup.downloading {
                let label = t("Cancel download");
                let button = widgets::outline_button("voice-setup-stop", None, label, false, theme);
                row.push(
                    widgets::full_size(button)
                        .when(!manages, |button| button.opacity(0.64))
                        .when(manages, |button| {
                            button.on_click(cx.listener(|this, _, _, cx| {
                                this.voice.update(cx, |voice, cx| voice.cancel_download(cx));
                            }))
                        })
                        .into_any_element(),
                );
            }
            if setup.model.is_some() {
                let blocked = !manages || setup.downloading || !supported;
                let label = if setup.downloading {
                    t("Downloading…")
                } else if setup.error.is_some() {
                    t("Try again")
                } else if manages {
                    t("Download model")
                } else {
                    t("Needs an admin to download")
                };
                let button = wizard::primary_button("voice-setup-download", label, blocked, theme);
                row.push(
                    full(button)
                        .when(!blocked, |button| {
                            widgets::tabbed(button, theme).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.voice.update(cx, |voice, cx| voice.download_model(cx));
                                },
                            ))
                        })
                        .into_any_element(),
                );
            }
            buttons = row;
        } else {
            title = t("Voice input is ready");
            description = t("Pick a microphone, then start talking.").to_owned();
            body = self.microphone(theme, cx);
            leading = ghost("voice-setup-settings", t("Voice settings"))
                .on_click(cx.listener(|this, _, _, cx| this.leave_for("/settings/voice", cx)));
            let label = SharedString::default();
            let button = wizard::primary_button("voice-setup-start", label, false, theme);
            let button = full(button)
                .gap(dp(8.))
                .child(icon("mic", dp(16.), theme.primary_foreground))
                .child(t("Start dictating"));
            buttons = vec![
                widgets::tabbed(button, theme)
                    .on_click(cx.listener(|this, _, window, cx| {
                        let voice = this.voice.clone();
                        window.defer(cx, move |_, cx| {
                            voice.update(cx, |voice, cx| voice.start_after_setup(cx));
                        });
                    }))
                    .into_any_element(),
            ];
        }
        let children = vec![
            wizard::header(
                title,
                Some(div().child(description).into_any_element()),
                None,
                theme,
            ),
            wizard::panel(
                "voice-setup",
                div().text_sm().line_height(dp(20.)).child(body),
                theme,
            ),
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .px_6()
                .py_4()
                .child(leading)
                .child(div().flex().gap_2().children(buttons))
                .into_any_element(),
        ];
        let root = div().id("voice-setup");
        crate::dialog::hold_focus(root, "voice-setup".into(), window, cx)
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .bg(crate::ui::backdrop(theme))
            .child(crate::ui::frost())
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close(cx)),
            )
            .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    if this.menu.take().is_none() {
                        this.close(cx);
                    }
                    cx.notify();
                }
            }))
            .child(
                wizard::alert_card("voice-setup-card", 576., children, theme).child(
                    div().absolute().top_2().right_2().child(
                        widgets::ghost_button("voice-setup-close", Some("x"), None, 32., theme)
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    ),
                ),
            )
            .into_any_element()
    }
}
