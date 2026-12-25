//! `VoiceSettingsPanel`'s top level: transcription and read aloud. This client has no dictation
//! or speech output yet, so the destination, cleanup, provider and microphone controls are shown
//! inert; the dictionaries and the recognition and shortcut preferences are saved.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::Value;

use super::Choice;
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{SettingsView, page_section, title};
use crate::theme::Theme;
use crate::ui::icon;

fn inert_select(icon_name: &'static str, label: &str, theme: &Theme) -> AnyElement {
    div()
        .opacity(0.64)
        .child(widgets::select_trigger(
            SharedString::from(format!("voice-{label}")),
            Some(
                icon(icon_name, dp(16.), theme.foreground)
                    .opacity(0.8)
                    .into_any_element(),
            ),
            label.to_owned(),
            160.,
            theme,
        ))
        .into_any_element()
}

/// `DictionaryEditor`: words added from a comma-separated field, removed from their chips.
fn dictionary_editor(
    view: &mut SettingsView,
    id: &'static str,
    key: &'static str,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let words: Vec<String> = view
        .value(key, cx)
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|word| word.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let field_id = format!("{id}-search");
    let draft = view
        .inputs
        .get(&field_id)
        .map(|input| input.read(cx).value().to_string())
        .unwrap_or_default();
    let input = view.bare_text_field(
        &field_id,
        "",
        t("Add words, separated by commas"),
        window,
        cx,
        |_, _, cx| cx.notify(),
    );
    let add_words = {
        let words = words.clone();
        let field_id = field_id.clone();
        move |this: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>| {
            let Some(input) = this.inputs.get(&field_id).cloned() else {
                return;
            };
            let text = input.read(cx).value().to_string();
            let mut next = words.clone();
            for word in text
                .split(',')
                .map(str::trim)
                .filter(|word| !word.is_empty())
            {
                if !next
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(word))
                {
                    next.push(word.to_owned());
                }
            }
            input.update(cx, |input, cx| input.set_value("", window, cx));
            this.update(
                vec![(
                    key,
                    Value::Array(next.into_iter().map(Value::from).collect()),
                )],
                cx,
            );
        }
    };
    let can_add = !draft.trim().is_empty();
    let chips = div()
        .flex()
        .flex_wrap()
        .gap_1()
        .children(words.iter().enumerate().map(|(index, word)| {
            let remaining: Vec<Value> = words
                .iter()
                .enumerate()
                .filter(|(at, _)| *at != index)
                .map(|(_, word)| Value::from(word.clone()))
                .collect();
            div()
                .id(SharedString::from(format!("{id}-word-{index}")))
                .flex()
                .items_center()
                .gap_1()
                .h(dp(24.))
                .px_2()
                .rounded(dp(6.))
                .bg(theme.foreground.opacity(0.04))
                .text_xs()
                .text_color(theme.foreground)
                .child(word.clone())
                .child(icon("x", dp(12.), theme.muted_foreground))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.update(vec![(key, Value::Array(remaining.clone()))], cx);
                }))
        }));
    div()
        .flex()
        .flex_col()
        .gap_2()
        .pt_3()
        .child(
            div()
                .flex()
                .gap_2()
                .child(
                    widgets::field(theme, None)
                        .flex_1()
                        .h(dp(32.))
                        .child(div().flex_1().child(input)),
                )
                .child(
                    widgets::full_size(widgets::outline_button(
                        SharedString::from(format!("{id}-add")),
                        Some("plus"),
                        t("Add"),
                        false,
                        theme,
                    ))
                    .when(can_add, |button| {
                        button.on_click(cx.listener(move |this, _, window, cx| {
                            add_words(this, window, cx);
                        }))
                    })
                    .when(!can_add, |button| button.opacity(0.64)),
                ),
        )
        .when(!words.is_empty(), |editor| editor.child(chips))
        .into_any_element()
}

/// `AdvancedGroup`: a small muted heading over its rows.
fn group(heading: &'static str, rows: Vec<AnyElement>, theme: &Theme) -> AnyElement {
    let divider = widgets::fade(theme.border, 0.5);
    div()
        .flex()
        .flex_col()
        .child(
            div()
                .px_4()
                .pt_4()
                .pb_1()
                .text_xs()
                .line_height(dp(16.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child(heading),
        )
        .children(rows.into_iter().enumerate().map(move |(index, row)| {
            div()
                .when(index > 0, |row| row.border_t_1().border_color(divider))
                .child(row)
        }))
        .into_any_element()
}

/// `MicrophoneOrderList` before any device is listed: the system default, in use.
fn microphone_list(theme: &Theme) -> AnyElement {
    let success = gpui_kit::Hsla::from(gpui_kit::rgb(0x00_bc_7d));
    div()
        .pt_3()
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .h(dp(38.))
                .px_3()
                .rounded(dp(8.))
                .border_1()
                .border_color(widgets::fade(theme.border, 0.6))
                .child(
                    div()
                        .w(dp(12.))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("1"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(t("System default")),
                )
                .child(
                    div()
                        .px_1()
                        .rounded(dp(4.))
                        .bg(success.opacity(0.12))
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(success)
                        .child(t("In use")),
                )
                .child(div().flex_1())
                // The drag handle, then the move buttons and the (empty) remove slot, `icon-xs`.
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(dp(2.))
                        .opacity(0.64)
                        .child(div().mr(dp(10.)).child(icon(
                            "grip-vertical",
                            dp(14.),
                            theme.muted_foreground,
                        )))
                        .children(["arrow-up", "arrow-down"].map(|name| {
                            div()
                                .flex()
                                .size(dp(24.))
                                .items_center()
                                .justify_center()
                                .child(icon(name, dp(14.), theme.muted_foreground))
                        }))
                        .child(div().size(dp(24.))),
                ),
        )
        .into_any_element()
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let dictionary_field = dictionary_editor(
        view,
        "speech-dictionary",
        "speechCustomWords",
        theme,
        window,
        cx,
    );
    let dictionary = Row::new(t("Your dictionary"))
        .description(t(
            "Names and terms to spell your way, saved on this device.",
        ))
        .children(div().pb_2().child(dictionary_field))
        .render(theme);
    let shared_field = dictionary_editor(
        view,
        "speech-project-dictionary",
        "speechProjectCustomWords",
        theme,
        window,
        cx,
    );
    // `ResolvedSettingsScope`'s label: the project and the checkouts in scope.
    let project = view.in_project().then(|| {
        let choices = view.project_choices(cx);
        let name = choices.into_iter().find(|choice| choice.picked);
        let name = name.map(|choice| choice.label).unwrap_or_default();
        let session = view.session.read(cx);
        match view.scope {
            Some(_) => format!("{name} / {}", session.environment_label()),
            None => format!("{name} / {}", t("All checkouts")),
        }
    });
    let shortcut_modes = [
        ("auto", t("Auto"), t("Tap to toggle, hold to talk")),
        (
            "hold",
            crate::i18n::meaning(0xcd68_c586_80f1_bf16, "Hold"),
            t("Record while held"),
        ),
        (
            "toggle",
            crate::i18n::meaning(0x7189_1fc6_045c_cfaf, "Toggle"),
            t("Tap to start, tap to stop"),
        ),
    ];
    let mode = view.value("voiceShortcutMode", cx);
    let hint = shortcut_modes
        .iter()
        .find(|(value, _, _)| mode == *value)
        .map_or(t("Tap to toggle, hold to talk"), |(_, _, hint)| hint);
    let shortcut = view.select(
        "dictation-shortcut-mode",
        &mode,
        shortcut_modes
            .iter()
            .map(|(value, label, hint)| {
                let mut choice = Choice::new(*value, *label);
                choice.description = Some((*hint).into());
                choice
            })
            .collect(),
        160.,
        theme,
        cx,
        |this, value, cx| this.update(vec![("voiceShortcutMode", value)], cx),
    );
    let advanced = view.advanced(
        "voice-advanced",
        vec![
            group(
                "Microphone",
                vec![
                    Row::new(t("Microphone"))
                        .description(t(
                            "Voice input uses the first connected microphone in this list.",
                        ))
                        .control(
                            widgets::outline_button(
                                "voice-refresh-microphones",
                                None,
                                "",
                                false,
                                theme,
                            )
                            .w(dp(28.))
                            .opacity(0.64)
                            .child(icon("refresh-cw", dp(14.), theme.foreground))
                            .into_any_element(),
                        )
                        .children(div().pb_2().child(microphone_list(theme)))
                        .render(theme),
                    Row::new(t("Test microphone"))
                        .description(t(
                            "Record ten seconds and play it back. The audio stays on this device.",
                        ))
                        .control(
                            widgets::outline_button(
                                "voice-test-microphone",
                                Some("mic"),
                                t("Record"),
                                false,
                                theme,
                            )
                            .opacity(0.64)
                            .into_any_element(),
                        )
                        .render(theme),
                    Row::new(t("Dictation shortcut"))
                        .description(format!("{hint}."))
                        .control(shortcut)
                        .render(theme),
                ],
                theme,
            ),
            group(
                "Recognition",
                vec![
                    view.switch_row(
                        "speech-silence-filtering",
                        t("Skip silence and background noise before transcribing."),
                        "speechSilenceFiltering",
                        theme,
                        cx,
                    ),
                    view.switch_row(
                        "remove-filler-words",
                        t("Drop “um” and “uh” from transcripts."),
                        "speechRemoveFillerWords",
                        theme,
                        cx,
                    ),
                ],
                theme,
            ),
            group(
                "Dictionary",
                vec![
                    Row::new(if project.is_some() {
                        t("Project dictionary")
                    } else {
                        t("Shared dictionary")
                    })
                    .description(match project {
                        Some(label) => tr!("Used by everyone who dictates in {label}.", label),
                        None => t("Used by everyone who dictates on this environment.").into(),
                    })
                    .reset(view.reset_for(
                        "speech-project-dictionary",
                        "speechProjectCustomWords",
                        theme,
                        cx,
                    ))
                    .children(div().pb_2().child(shared_field))
                    .render(theme),
                ],
                theme,
            ),
        ],
        theme,
        cx,
    );
    let transcription = vec![
        Row::new(title("voice-transcription-destination"))
            .description(t("Where your speech is turned into text."))
            .control(inert_select("mic-off", t("Not set"), theme))
            .render(theme),
        dictionary,
        Row::new(t("Clean up transcripts"))
            .description(
                t("Off by default. Sends the transcript and nearby draft text, never audio, to the cleanup model."),
            )
            .control(widgets::switch("speech-cleanup", false, true, theme))
            .render(theme),
        advanced,
    ];
    let read_aloud = vec![
        Row::new(t("Speech provider"))
            .description(
                t("Read completed replies with the play button beside Copy. Hosted providers receive the response text through the selected environment; a local model runs on it."),
            )
            .control(inert_select("volume-x", t("Off"), theme))
            .render(theme),
    ];
    vec![
        page_section(
            "voice-transcription",
            t("Transcription"),
            transcription,
            theme,
        ),
        page_section("read-aloud-section", t("Read aloud"), read_aloud, theme),
    ]
}
