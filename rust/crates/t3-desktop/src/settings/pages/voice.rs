//! `VoiceSettingsPanel`'s top level: transcription and read aloud. This client has no dictation
//! or speech output yet, so the destination, cleanup and provider controls are shown inert; the
//! dictionary (a device setting) works.

use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::Value;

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
                icon(icon_name, px(16.), theme.foreground)
                    .opacity(0.8)
                    .into_any_element(),
            ),
            label.to_owned(),
            160.,
            theme,
        ))
        .into_any_element()
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let words: Vec<String> = view
        .value("speechCustomWords", cx)
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|word| word.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let draft = view
        .inputs
        .get("speech-dictionary-search")
        .map(|input| input.read(cx).value().to_string())
        .unwrap_or_default();
    let input = view.bare_text_field(
        "speech-dictionary-search",
        "",
        "Add words, separated by commas",
        window,
        cx,
        |_, _, cx| cx.notify(),
    );
    let add_words = {
        let words = words.clone();
        move |this: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>| {
            let Some(input) = this.inputs.get("speech-dictionary-search").cloned() else {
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
                    "speechCustomWords",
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
                .id(SharedString::from(format!("speech-word-{index}")))
                .flex()
                .items_center()
                .gap_1()
                .h(px(24.))
                .px_2()
                .rounded(px(6.))
                .bg(theme.foreground.opacity(0.04))
                .text_xs()
                .text_color(theme.foreground)
                .child(word.clone())
                .child(icon("x", px(12.), theme.muted_foreground))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.update(
                        vec![("speechCustomWords", Value::Array(remaining.clone()))],
                        cx,
                    );
                }))
        }));
    let dictionary = Row::new(title("speech-dictionary"))
        .description("Names and terms to spell your way, saved on this device.")
        .children(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .pt_3()
                .pb_2()
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            widgets::field(theme, None)
                                .flex_1()
                                .h(px(32.))
                                .child(div().flex_1().child(input)),
                        )
                        .child(
                            widgets::outline_button(
                                "speech-add-word",
                                Some("plus"),
                                "Add",
                                false,
                                theme,
                            )
                            .h(px(32.))
                            .w(px(72.))
                            .when_else(
                                can_add,
                                |button| {
                                    button.on_click(cx.listener(move |this, _, window, cx| {
                                        add_words(this, window, cx);
                                    }))
                                },
                                |button| button.opacity(0.64),
                            ),
                        ),
                )
                .child(chips),
        )
        .render(theme);
    let transcription = vec![
        Row::new(title("voice-transcription-destination"))
            .description("Where your speech is turned into text.")
            .control(inert_select("mic-off", "Not set", theme))
            .render(theme),
        dictionary,
        Row::new("Clean up transcripts")
            .description(
                "Off by default. Sends the transcript and nearby draft text, never audio, to the cleanup model.",
            )
            .control(widgets::switch("speech-cleanup", false, true, theme))
            .render(theme),
    ];
    let read_aloud = vec![
        Row::new("Speech provider")
            .description(
                "Read completed replies with the play button beside Copy. Hosted providers receive the response text through the selected environment; a local model runs on it.",
            )
            .control(inert_select("volume-x", "Off", theme))
            .render(theme),
    ];
    let _ = FontWeight::MEDIUM;
    vec![
        page_section("voice-transcription", "Transcription", transcription, theme),
        page_section("read-aloud-section", "Read aloud", read_aloud, theme),
    ]
}

trait WhenElse: Sized {
    fn when_else(
        self,
        condition: bool,
        then: impl FnOnce(Self) -> Self,
        otherwise: impl FnOnce(Self) -> Self,
    ) -> Self {
        if condition {
            then(self)
        } else {
            otherwise(self)
        }
    }
}

impl<T> WhenElse for T {}
