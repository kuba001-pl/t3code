//! The model browser (`SpeechModelBrowser`): the models a machine can transcribe with, found by
//! name and language, with their benchmarks, and the test of the one that is used.

use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Div, Entity, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, Subscription, Window, deferred, div,
};
use serde_json::Value;
use t3_client::voice::LiveText;

use super::catalog::{self, Job};
use super::{deaf_text, job_button, percent, size_label};
use crate::i18n::{around, meaning, t};
use crate::i18n::{language_name, sort_languages};
use crate::menu;
use crate::palette::search::normalize;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row, fade};
use crate::settings::{SettingsView, jump, title};
use crate::theme::Theme;
use crate::ui::{Tipped as _, icon};
use crate::voice::text::{Role, recommend, seconds_per_30s};
use crate::voice::ui::Mic;
use crate::voice::{self, Draft, Editor, Phase};

/// Who records the test.
pub const TEST: &str = "voice-test";
/// The field for the path of a model that is on the machine already.
pub const PATH: &str = "voice-model-path-search";

/// Which models a browser shows, and what its parts are called.
pub struct Shelf {
    search: &'static str,
    hint: fn() -> &'static str,
    languages: &'static str,
    language_search: &'static str,
    sort: &'static str,
    sorts: &'static [Sort],
    of: fn(&mut super::State) -> &mut Browser,
}

/// The models that transcribe.
const HEARING: Shelf = Shelf {
    search: "voice-models-search",
    hint: || t("Search models"),
    languages: "voice-models-languages",
    language_search: "voice-models-language-search",
    sort: "voice-models-sort",
    sorts: &[Sort::Recommended, Sort::Size, Sort::Accuracy, Sort::Speed],
    of: |state| &mut state.browser,
};

/// The models that read aloud.
pub const READING: Shelf = Shelf {
    search: "reading-models-search",
    hint: || t("Search speech models"),
    languages: "reading-models-languages",
    language_search: "reading-models-language-search",
    sort: "reading-models-sort",
    sorts: &[Sort::Recommended, Sort::Size],
    of: |state| &mut state.reading_browser,
};
/// The widths from which the toolbar shows its labels and a card its buttons beside the text.
const LABELS: f32 = 544.;
pub const BESIDE: f32 = 448.;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Recommended,
    Size,
    Accuracy,
    Speed,
}

impl Sort {
    fn label(self) -> &'static str {
        match self {
            Self::Recommended => t("Recommended"),
            Self::Size => t("Smallest"),
            Self::Accuracy => t("Most accurate"),
            Self::Speed => t("Fastest"),
        }
    }
}

#[derive(Default)]
pub struct Browser {
    sort: Sort,
    downloaded_only: bool,
    /// Every language in turn until someone picks.
    languages: Option<Vec<String>>,
    transcript: Option<Entity<Transcript>>,
}

/// `orderSpeechLanguages`' common ones.
const COMMON: [&str; 28] = [
    "en", "zh", "hi", "es", "fr", "bn", "pt", "id", "ur", "ru", "de", "ja", "mr", "vi", "te", "sw",
    "ha", "tr", "tl", "ta", "jw", "ko", "am", "th", "it", "gu", "kn", "yo",
];

fn languages(model: &Value) -> impl Iterator<Item = &str> {
    let languages = model["languages"].as_array().into_iter().flatten();
    languages.filter_map(Value::as_str)
}

/// Every language a model hears: what the person speaks first, then the common ones, then by name.
fn spoken(models: &[Value], preferred: &[String]) -> Vec<String> {
    let mut codes: Vec<String> = Vec::new();
    for code in models.iter().flat_map(languages) {
        if !codes.iter().any(|known| known == code) {
            codes.push(code.to_owned());
        }
    }
    sort_languages(&mut codes);
    let order: Vec<&str> = preferred.iter().map(String::as_str).chain(COMMON).collect();
    codes.sort_by_key(|code| order.iter().position(|known| known == code).unwrap_or(999));
    codes
}

fn standing(model: &Value) -> u8 {
    match model["state"].as_str() {
        _ if model["active"] == true => 0,
        Some("installed") => 1,
        Some("downloading" | "verifying") => 2,
        _ => 3,
    }
}

/// What the list is narrowed to.
struct Filter<'a> {
    query: &'a str,
    languages: &'a [String],
    downloaded_only: bool,
    sort: Sort,
    tier: Option<&'a str>,
}

/// `filterSpeechModels`.
fn filtered<'a>(models: &'a [Value], filter: &Filter, ranks: &[(&str, Role)]) -> Vec<&'a Value> {
    let query = filter.query.trim().to_lowercase();
    let accuracy = filter.languages.first().map_or("en", String::as_str);
    let score = |model: &Value| match filter.sort {
        Sort::Size => model["size"].as_f64().unwrap_or(f64::INFINITY),
        Sort::Accuracy => model["benchmark"]["accuracy"][accuracy]["errorPercent"]
            .as_f64()
            .unwrap_or(f64::INFINITY),
        Sort::Speed => {
            let seconds = filter.tier.and_then(|tier| seconds_per_30s(model, tier));
            seconds.unwrap_or(f64::INFINITY)
        }
        Sort::Recommended => {
            let rank = ranks.iter().position(|(id, _)| model["id"] == **id);
            f64::from(standing(model)) * 4. + rank.map_or(3., |rank| rank as f64)
        }
    };
    let mut kept: Vec<&Value> = models
        .iter()
        .filter(|model| {
            let hears = |code: &String| languages(model).any(|known| known == code);
            let text = |key: &str| model[key].as_str().unwrap_or_default();
            let named = format!("{} {}", text("name"), text("description"));
            filter.languages.iter().all(hears)
                && (!filter.downloaded_only || model["state"] == "installed")
                && named.to_lowercase().contains(&query)
        })
        .collect();
    kept.sort_by(|a, b| {
        let by_score = score(a).total_cmp(&score(b));
        by_score.then(standing(a).cmp(&standing(b)))
    });
    kept
}

/// Two digits after the point at most, as the locale writes them.
fn decimal(value: f64) -> String {
    crate::locale::hundredths(value)
}

/// A menu under the right end of its trigger.
fn dropped(trigger: Stateful<Div>, popup: Option<AnyElement>) -> AnyElement {
    let popup = popup.map(|popup| {
        let anchor =
            gpui_kit::Bounds::new(gpui_kit::Point::default(), gpui_kit::size(dp(1.), dp(32.)));
        deferred(
            div().absolute().top_0().right_0().w(dp(1.)).child(
                gpui_kit::anchored()
                    .position_mode(gpui_kit::AnchoredPositionMode::Local)
                    .anchor(gpui_kit::Anchor::TopRight)
                    .attach(anchor, gpui_kit::Anchor::BottomRight)
                    .offset(gpui_kit::point(gpui_kit::px(0.), dp(4.)))
                    .snap_to_window_with_margin(dp(4.))
                    .child(popup),
            ),
        )
        .with_priority(1)
    });
    div()
        .relative()
        .flex_none()
        .child(trigger)
        .children(popup)
        .into_any_element()
}

fn trigger(
    id: &'static str,
    // The field of the menu, which opens empty.
    search: Option<&'static str>,
    glyph: &'static str,
    label: SharedString,
    labelled: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Stateful<Div> {
    let mark = icon(glyph, dp(16.), theme.muted_foreground);
    let button = widgets::outline_button_with(id, Some(mark.into_any_element()), "", false, theme);
    widgets::full_size(button)
        .max_w(dp(224.))
        .when(labelled, |button| {
            button.child(div().min_w_0().truncate().child(label))
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            if let Some(search) = search {
                this.inputs.remove(search);
            }
            this.toggle_menu(id, cx);
        }))
}

#[allow(clippy::too_many_arguments)]
fn language_menu(
    view: &mut SettingsView,
    shelf: &'static Shelf,
    codes: &[String],
    picked: &[String],
    labelled: bool,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let label: SharedString = if picked.is_empty() {
        t("All languages").into()
    } else {
        let names: Vec<&str> = picked.iter().map(|code| language_name(code)).collect();
        names.join(", ").into()
    };
    let button = trigger(
        shelf.languages,
        Some(shelf.language_search),
        "languages",
        label,
        labelled,
        theme,
        cx,
    );
    if view.open_menu.as_deref() != Some(shelf.languages) {
        return dropped(button, None);
    }
    let fresh = !view.inputs.contains_key(shelf.language_search);
    let hint = meaning(0x8718_916f_bebb_c891, "Search languages");
    view.unframed_field(shelf.language_search, "", hint, window, cx, |_, _, _| {});
    let input = view.inputs[shelf.language_search].clone();
    let focus = input.read(cx).focus_handle(cx);
    if fresh {
        window.focus(&focus, cx);
    }
    let query = normalize(input.read(cx).value().trim());
    let row = |code: Option<&String>, cx: &mut Context<SettingsView>| {
        let checked = match code {
            Some(code) => picked.contains(code),
            None => picked.is_empty(),
        };
        let name = code.map_or(t("All languages"), |code| language_name(code));
        let id = SharedString::from(format!(
            "voice-language-{}",
            code.map_or("all", String::as_str)
        ));
        let mut next = picked.to_vec();
        match code {
            Some(code) if checked => next.retain(|held| held != code),
            Some(code) => next.push(code.clone()),
            None => next.clear(),
        }
        menu::checkbox(id, checked, menu::Name(name.to_owned().into()), theme)
            .on_click(cx.listener(move |this, _, _, cx| {
                (shelf.of)(&mut this.voice).languages = Some(next.clone());
                cx.notify();
            }))
            .into_any_element()
    };
    let mut rows: Vec<AnyElement> = Vec::new();
    if query.is_empty() {
        rows.push(row(None, cx));
    }
    let matches = codes.iter().filter(|code| {
        code.to_lowercase().contains(&query) || normalize(language_name(code)).contains(&query)
    });
    let matches: Vec<&String> = matches.collect();
    for code in &matches {
        rows.push(row(Some(code), cx));
    }
    if matches.is_empty() {
        let none = div()
            .px_2()
            .py(dp(6.))
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.muted_foreground)
            .child(t("No languages match."));
        rows.push(none.into_any_element());
    }
    let focused = focus.is_focused(window);
    let list = menu::List::new("voice-models-language-list");
    let popup = menu::panel(theme)
        .searched_by(focus, !query.is_empty())
        .id("voice-models-language-popup")
        .child(menu::search_field(&input, focused, theme))
        .child(list.max_h(dp(288.)).p_1().children(rows))
        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)));
    dropped(button, Some(popup.into_any_element()))
}

fn sort_menu(
    view: &mut SettingsView,
    shelf: &'static Shelf,
    accuracy: &str,
    labelled: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let browser = (shelf.of)(&mut view.voice);
    let (sort, downloaded) = (browser.sort, browser.downloaded_only);
    let label = sort.label().into();
    let button = trigger(
        shelf.sort,
        None,
        "arrow-down-up",
        label,
        labelled,
        theme,
        cx,
    );
    if view.open_menu.as_deref() != Some(shelf.sort) {
        return dropped(button, None);
    }
    let rows = shelf.sorts.iter().enumerate().map(|(index, value)| {
        let value = *value;
        let name: SharedString = match value {
            Sort::Accuracy => tr!(
                "Most accurate in {language}",
                language = language_name(accuracy)
            )
            .into(),
            value => value.label().into(),
        };
        let checked = value == sort;
        let id = SharedString::from(format!("voice-models-sort-{index}"));
        menu::radio(id, None, name, checked, theme)
            .children(menu::tick(checked, theme))
            .on_click(cx.listener(move |this, _, _, cx| {
                (shelf.of)(&mut this.voice).sort = value;
                this.open_menu = None;
                cx.notify();
            }))
    });
    let rows: Vec<_> = rows.collect();
    let only = menu::Name(t("Downloaded only").into());
    let popup = menu::surface(theme)
        .id("voice-models-sort-popup")
        .child(menu::group_label(t("Sort by"), theme))
        .children(rows)
        .child(menu::separator(theme))
        .child(
            menu::checkbox("voice-models-downloaded", downloaded, only, theme).on_click(
                cx.listener(move |this, _, _, cx| {
                    (shelf.of)(&mut this.voice).downloaded_only = !downloaded;
                    cx.notify();
                }),
            ),
        )
        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)));
    dropped(button, Some(popup.into_any_element()))
}

fn search_field(
    view: &mut SettingsView,
    shelf: &'static Shelf,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let hint = (shelf.hint)();
    let field = view.unframed_field(shelf.search, "", hint, window, cx, |_, _, _| {});
    let input = view.inputs[shelf.search].clone();
    let focused = input.read(cx).focus_handle(cx).is_focused(window);
    widgets::field(theme, None)
        .flex_1()
        .min_w_0()
        .h(dp(34.))
        .gap_2()
        .px(dp(11.))
        .when(focused, |field| widgets::focus_ring(field, theme))
        .capture_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
            let keys = &event.keystroke;
            let input = this.inputs.get(shelf.search).cloned();
            if keys.key == "escape"
                && !keys.modifiers.modified()
                && let Some(input) = input
                && !input.read(cx).value().is_empty()
            {
                cx.stop_propagation();
                input.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }))
        .child(
            icon("search", dp(16.), theme.foreground)
                .opacity(0.8)
                .mx(dp(widgets::ICON_INSET)),
        )
        .child(div().flex_1().min_w_0().child(field))
        .into_any_element()
}

/// `Badge variant="outline"` with an icon.
pub fn badge(
    id: SharedString,
    glyph: &'static str,
    label: &'static str,
    tip: Option<&'static str>,
    theme: &Theme,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .h(dp(18.))
        .px(dp(3.))
        .gap(dp(8.))
        .rounded(dp(4.))
        .border_1()
        .border_color(theme.input)
        .bg(widgets::field_bg(theme))
        .text_xs()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(icon(glyph, dp(12.), theme.foreground).opacity(0.8))
        .child(label)
        .map(|badge| match tip {
            Some(tip) => badge.tip(tip),
            None => badge,
        })
        .into_any_element()
}

/// Its middle part strong, its words apart so that the line breaks between facts only.
fn fact(before: String, strong: String, after: String, theme: &Theme) -> Div {
    let strong = div()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(strong);
    div()
        .flex()
        .whitespace_nowrap()
        .child(before.replace(' ', "\u{a0}"))
        .child(strong)
        .child(after.replace(' ', "\u{a0}"))
}

/// `ModelBenchmarks`.
fn benchmarks(model: &Value, picked: &[String], tier: Option<&str>, theme: &Theme) -> Div {
    let data = &model["benchmark"];
    let mut facts: Vec<Div> = Vec::new();
    if !data.is_null() {
        let fallback = || {
            let scored = languages(model).find(|code| !data["accuracy"][*code].is_null());
            scored.or_else(|| languages(model).next())
        };
        let codes: Vec<&str> = if picked.is_empty() {
            fallback().into_iter().collect()
        } else {
            picked.iter().map(String::as_str).collect()
        };
        for code in codes {
            let score = &data["accuracy"][code];
            let name = language_name(code);
            facts.push(if score.is_null() {
                div().child(tr!("{}: not benchmarked", _ = name))
            } else {
                let grade = score["grade"].as_str().unwrap_or_default();
                let error = decimal(score["errorPercent"].as_f64().unwrap_or_default());
                let pieces = tr_pieces!("{}: {} ({}% error)", _ = name, _ = grade, _ = error);
                let [before, strong, after] = around(pieces);
                fact(before, strong, after, theme)
            });
        }
        let speeds = &data["secondsPer30s"];
        let unknown = tier.is_none_or(|tier| speeds.is_object() && speeds.get(tier).is_none());
        let seconds = tier.and_then(|tier| seconds_per_30s(model, tier));
        facts.push(match seconds {
            Some(seconds) => {
                let pieces = tr_pieces!("Speed: {} s / 30 s", _ = decimal(seconds));
                let [before, strong, after] = around(pieces);
                fact(before, strong, after, theme)
            }
            None if unknown => div().child(t("Speed: update server for this benchmark")),
            None => div().child(t("Speed: not benchmarked")),
        });
    }
    let count = languages(model).count();
    if count > 1 {
        facts.push(div().child(tr!("{count} languages", count)));
    } else if data.is_null() {
        let only = languages(model).next().unwrap_or_default();
        facts.push(div().child(language_name(only).to_owned()));
    }
    facts.push(div().child(size_label(model, "size")));
    crate::prefs::tabular(div())
        .mt_1()
        .flex()
        .flex_wrap()
        .gap_x_3()
        .gap_y_1()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .children(facts)
}

fn role_badge(id: &str, role: Role, theme: &Theme) -> AnyElement {
    let (label, tip) = match role {
        Role::Recommended => (
            t("Recommended"),
            t(
                "Balanced accuracy and speed for your selected languages on Handy’s reference benchmarks.",
            ),
        ),
        Role::Faster => (
            meaning(0x2f66_d69e_ba48_ff4c, "Faster"),
            t("Quicker than Recommended on this reference tier, with useful accuracy."),
        ),
        Role::Accurate => (
            t("More accurate"),
            t(
                "Higher accuracy with a longer reference processing budget for your selected languages.",
            ),
        ),
    };
    let id = SharedString::from(format!("model-role-{id}"));
    badge(id, "star", label, Some(tip), theme)
}

/// The bar and the line of a download.
pub fn progress(state: &str, done: u8, theme: &Theme) -> Div {
    let line = if state == "verifying" {
        t("Verifying download…").to_owned()
    } else {
        tr!("{percent}% downloaded", percent = done)
    };
    let share = gpui_kit::relative(f32::from(done) / 100.);
    let bar = div().h_full().w(share).bg(theme.primary);
    div()
        .mt_2()
        .child(
            div()
                .h(dp(4.))
                .overflow_hidden()
                .rounded_full()
                .bg(theme.muted)
                .child(bar),
        )
        .child(
            div()
                .mt_1()
                .text_size(dp(11.))
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(line),
        )
}

fn details(
    model: &Value,
    state: &str,
    picked: &[String],
    tier: Option<&str>,
    role: Option<Role>,
    theme: &Theme,
) -> Div {
    let id = model["id"].as_str().unwrap_or_default();
    let name = model["name"].as_str().unwrap_or_default().to_owned();
    let badge_of = |kind: &str| SharedString::from(format!("model-{kind}-{id}"));
    let streams = (model["supportsStreaming"] == true).then(|| {
        badge(
            badge_of("streams"),
            "audio-lines",
            meaning(0x1f78_b910_c2f0_f606, "Streaming"),
            Some(t("This model can transcribe speech while you record.")),
            theme,
        )
    });
    let translates = (model["supportsTranslation"] == true).then(|| {
        badge(
            badge_of("translates"),
            "languages",
            t("Translate"),
            Some(t("Can write English text from speech in another language. Turn on Translate to English to use it.")),
            theme,
        )
    });
    let description = model["description"]
        .as_str()
        .filter(|text| !text.is_empty());
    let linked = model["linkedFrom"].as_str();
    let progress = matches!(state, "downloading" | "verifying")
        .then(|| progress(state, percent(model), theme));
    div()
        .min_w_0()
        .flex_1()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(dp(6.))
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(name),
                )
                .children(role.map(|role| role_badge(id, role, theme)))
                .children(streams)
                .children(translates),
        )
        .children(description.map(|text| {
            div()
                .mt(dp(2.))
                .text_xs()
                .line_height(dp(18.))
                .text_color(theme.muted_foreground)
                .child(text.to_owned())
        }))
        .children(linked.map(|path| {
            div()
                .mt(dp(2.))
                .text_size(dp(11.))
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(tr!("Using your file at {}", _ = path))
        }))
        .child(benchmarks(model, picked, tier, theme))
        .children(progress)
}

/// What is heard while the test records, then the transcript.
struct Transcript {
    levels: Entity<voice::Levels>,
    preview: Option<LiveText>,
    text: Option<String>,
    _follow: Subscription,
}

impl Transcript {
    fn new(voice: &Entity<voice::Voice>, cx: &mut Context<Self>) -> Self {
        let levels = voice.read(cx).levels.clone();
        Self {
            _follow: cx.observe(&levels, |this, levels, cx| {
                let preview = &levels.read(cx).preview;
                if *preview != this.preview {
                    this.preview = preview.clone();
                    cx.notify();
                }
            }),
            levels,
            preview: None,
            text: None,
        }
    }
}

impl Render for Transcript {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::ui::theme(cx).clone();
        let recording = voice::handle(cx).is_some_and(|voice| {
            let seen = voice.read(cx).view(TEST, false);
            seen.phase.is_busy()
        });
        let live = self.levels.read(cx).preview.clone().filter(|_| recording);
        let line = div()
            .min_w_0()
            .flex_1()
            .py(dp(6.))
            .text_sm()
            .line_height(dp(22.75))
            .text_color(theme.foreground);
        match (live, &self.text) {
            (Some(live), _) => {
                let start = live.committed.len();
                let text = format!("{}{}", live.committed, live.tentative);
                let faint = gpui_kit::HighlightStyle {
                    color: Some(theme.muted_foreground),
                    ..Default::default()
                };
                let range = start..text.len();
                let marks = (!range.is_empty()).then_some((range, faint));
                line.child(gpui_kit::StyledText::new(text).with_highlights(marks))
            }
            (None, Some(text)) if text.is_empty() => {
                line.child(t("No speech recognized. Try again."))
            }
            (None, Some(text)) => line.child(text.clone()),
            (None, None) => line
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(t(
                    "Say a sentence. Cleanup is skipped, so you see exactly what the model heard.",
                )),
        }
    }
}

/// The test's microphone: it records for the machine and the project of the page.
fn mic(view: &SettingsView, transcript: Option<&Entity<Transcript>>, cx: &gpui_kit::App) -> Mic {
    let session = view.session.read(cx);
    let server = session.key;
    let project = view.selected_project.clone().filter(|_| view.in_project());
    let shown = transcript.map(Entity::downgrade);
    Mic {
        owner: TEST.into(),
        editor: Rc::new(move |_, _| {
            let (read, write) = (shown.clone()?, shown.clone()?);
            Some(Editor {
                owner: TEST.into(),
                label: None,
                server,
                project: project.clone(),
                persistent: false,
                offers_setup: false,
                inline_setup: false,
                cleanup: false,
                live_text: true,
                is_shown: Rc::new(|_| true),
                open: None,
                read: Rc::new(move |cx| {
                    let transcript = read.upgrade()?;
                    let text = transcript.read(cx).text.clone().unwrap_or_default();
                    Some(Draft::at_end(text))
                }),
                write: Rc::new(move |text, _, cx| {
                    let _ = write.update(cx, |transcript, cx| {
                        transcript.text = Some(text);
                        cx.notify();
                    });
                }),
            })
        }),
        offers_setup: false,
        disabled: false,
        compact: true,
    }
}

fn start_test(view: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>) {
    let Some(voice) = voice::handle(cx) else {
        return;
    };
    let transcript = match &view.voice.browser.transcript {
        Some(transcript) => transcript.clone(),
        None => cx.new(|cx| Transcript::new(&voice, cx)),
    };
    let mic = mic(view, Some(&transcript), cx);
    view.voice.browser.transcript = Some(transcript);
    mic.press(window, cx);
    cx.notify();
}

fn test_controls(
    view: &SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let voice = voice::handle(cx)?;
    let voice = voice.read(cx);
    let seen = voice.view(TEST, false);
    let (phase, available) = (seen.phase, seen.available);
    if phase != Phase::Idle {
        let transcript = view.voice.browser.transcript.as_ref();
        return mic(view, transcript, cx).controls(theme, cx);
    }
    if !available {
        let status = voice.status().filter(|status| status["supported"] == false);
        let reason = status.and_then(|status| status["reason"].as_str());
        let reason = reason.unwrap_or_else(|| t("Waiting for the environment to connect"));
        let line = div()
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(reason.to_owned());
        return Some(line.into_any_element());
    }
    let mark = icon("mic", dp(16.), theme.muted_foreground);
    let mark = Some(mark.into_any_element());
    let button =
        widgets::outline_button_with("voice-test-model", mark, t("Test model"), false, theme)
            .on_hover(|over, _, cx| {
                if *over && let Some(voice) = voice::handle(cx) {
                    voice.update(cx, voice::Voice::prewarm);
                }
            })
            .on_click(cx.listener(|this, _, window, cx| start_test(this, window, cx)));
    Some(button.into_any_element())
}

/// `Button variant="secondary" disabled`.
pub fn selected_mark(theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(6.))
        .h(dp(28.))
        .px(dp(10.))
        .rounded(crate::theme::radius())
        .bg(secondary(theme))
        .opacity(0.64)
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(icon("check", dp(16.), theme.foreground).mx(dp(-2.)))
        .child(t("Selected"))
        .into_any_element()
}

fn card(
    view: &SettingsView,
    model: &Value,
    picked: &[String],
    tier: Option<&str>,
    role: Option<Role>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let catalog = &view.voice.catalog;
    let id = model["id"].as_str().unwrap_or_default().to_owned();
    let name = model["name"].as_str().unwrap_or_default().to_owned();
    let state = catalog.state(model);
    let free = !catalog.is_locked();
    let active = model["active"] == true;
    let transcript = view.voice.browser.transcript.clone().filter(|_| active);
    let beside = widgets::place() - 58. >= BESIDE && transcript.is_none();
    let key = |kind: &str| SharedString::from(format!("model-{kind}-{id}"));
    let owned = id.clone();
    let main: AnyElement = if matches!(state, "downloading" | "verifying") {
        let job = move || Job::Cancel(owned.clone());
        let label = tr!("Cancel {name} download", name);
        job_button(
            key("cancel"),
            None,
            "",
            catalog.can_cancel(),
            job,
            theme,
            cx,
        )
        .w(dp(28.))
        .px_0()
        .child(icon("x", dp(14.), theme.muted_foreground))
        .tip(label)
        .into_any_element()
    } else if state == "downloadable" {
        let job = move || Job::Download(owned.clone());
        let label = t("Download");
        job_button(key("get"), Some("download"), label, free, job, theme, cx).into_any_element()
    } else if active {
        selected_mark(theme)
    } else {
        let job = move || Job::Select(owned.clone());
        job_button(key("use"), None, t("Use model"), free, job, theme, cx).into_any_element()
    };
    let remove = (state == "installed").then(|| {
        let linked = !model["linkedFrom"].is_null();
        let label = if linked {
            tr!("Stop using your {name} file; the file stays on disk", name)
        } else {
            tr!("Delete {name}", name)
        };
        let owned = id.clone();
        let job = move || Job::Remove(owned.clone());
        let glyph = if linked { "unplug" } else { "trash-2" };
        job_button(key("remove"), None, "", free, job, theme, cx)
            .w(dp(28.))
            .px_0()
            .child(icon(glyph, dp(16.), theme.muted_foreground))
            .tip(label)
    });
    let test = active.then(|| test_controls(view, theme, cx)).flatten();
    let buttons = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(dp(6.))
        .child(main)
        .children(remove);
    // Under the text the test takes a line of its own below the buttons.
    let buttons = if beside {
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(6.))
            .children(test)
            .child(buttons)
    } else {
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap(dp(6.))
            .child(buttons)
            .children(test)
    };
    let panel = transcript.map(|transcript| {
        div()
            .mt_3()
            .flex()
            .items_start()
            .gap_3()
            .rounded(crate::theme::radius())
            .border_1()
            .border_color(fade(theme.border, 0.6))
            .bg(fade(theme.muted, 0.3))
            .py_1()
            .pl_3()
            .pr_1()
            .child(div().flex_1().min_w_0().child(transcript))
            .child(
                widgets::ghost_muted_button("voice-test-close", Some("x"), None, 28., theme)
                    .tip(t("Close model test"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(voice) = voice::handle(cx) {
                            voice.update(cx, |voice, cx| voice.cancel(TEST, cx));
                        }
                        this.voice.browser.transcript = None;
                        cx.notify();
                    })),
            )
    });
    let details = details(model, state, picked, tier, role, theme);
    div()
        .relative()
        .when(active, |card| {
            card.children(jump::mark(&title("transcription-test"), theme))
        })
        .px_3()
        .py_3()
        .child(
            div()
                .flex()
                .when(beside, |row| row.items_start().gap_4())
                .when(!beside, |row| row.flex_col().gap(dp(10.)))
                .child(details)
                .child(buttons),
        )
        .children(panel)
        .into_any_element()
}

fn link_form(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let hint = t("Already downloaded elsewhere? Paste the model file or folder path");
    let field = view
        .unframed_field(PATH, "", hint, window, cx, |_, _, _| {})
        .text_xs();
    let input = view.inputs[PATH].clone();
    let focused = input.read(cx).focus_handle(cx).is_focused(window);
    let path = input.read(cx).value().to_string();
    let ready = !view.voice.catalog.is_locked() && !path.trim().is_empty();
    let submitted = path.clone();
    let field = widgets::field(theme, None)
        .w_full()
        // `Input size="compact"`.
        .h(dp(30.))
        .rounded(dp(6.))
        .when(focused, |field| widgets::focus_ring(field, theme))
        .capture_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
            if event.keystroke.key == "enter" {
                cx.stop_propagation();
                if ready {
                    catalog::run(this, Job::Link(submitted.clone()), cx);
                }
            }
        }))
        .child(div().flex_1().min_w_0().child(field));
    let job = move || Job::Link(path.clone());
    let button = job_button(
        "voice-model-link",
        None,
        t("Use existing"),
        ready,
        job,
        theme,
        cx,
    );
    div()
        .mb_2()
        .flex()
        .gap_2()
        .map(|form| {
            if widgets::place() - 32. >= BESIDE {
                form.items_center()
            } else {
                form.flex_col().items_start()
            }
        })
        .child(div().flex_1().w_full().min_w_0().child(field))
        .child(button)
        .into_any_element()
}

/// What the toolbar over the models narrows them to.
pub struct Toolbar {
    pub row: Div,
    pub query: String,
    pub picked: Vec<String>,
    pub sort: Sort,
    pub downloaded_only: bool,
}

/// `ModelCatalogToolbar`.
pub fn toolbar(
    view: &mut SettingsView,
    shelf: &'static Shelf,
    models: &[Value],
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Toolbar {
    let preferred = crate::i18n::preferred_languages();
    let codes = spoken(models, &preferred);
    let browser = (shelf.of)(&mut view.voice);
    let (sort, downloaded_only) = (browser.sort, browser.downloaded_only);
    let picked = browser.languages.clone().unwrap_or_else(|| {
        let own = preferred.iter().find(|code| codes.contains(code));
        own.cloned().into_iter().collect()
    });
    let labelled = widgets::place() - 32. >= LABELS;
    let search = search_field(view, shelf, theme, window, cx);
    let query = view.inputs[shelf.search].read(cx).value().to_string();
    let language = language_menu(view, shelf, &codes, &picked, labelled, theme, window, cx);
    let accuracy = picked.first().map_or("en", String::as_str);
    let order = sort_menu(view, shelf, accuracy, labelled, theme, cx);
    let row = div()
        .mt_3()
        .flex()
        .min_w_0()
        .gap_2()
        .child(search)
        .child(language)
        .child(order);
    Toolbar {
        row,
        query,
        picked,
        sort,
        downloaded_only,
    }
}

/// The frame the cards scroll in. `is_empty`: none of them is a match.
pub fn shelf_list(
    view: &mut SettingsView,
    id: &'static str,
    cards: Vec<AnyElement>,
    is_empty: bool,
    theme: &Theme,
) -> Div {
    let line = fade(theme.border, 0.6);
    let empty = (is_empty || cards.is_empty()).then(|| {
        div()
            .px_3()
            .py_3()
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.muted_foreground)
            .child(t("No models match."))
    });
    let scroll = view.nested_scrolls.entry(id).or_default().clone();
    let area = div().id(id).max_h(dp(382.)).children(empty);
    let area = area.children(cards.into_iter().enumerate().map(|(index, card)| {
        div()
            .when(index > 0, |card| card.border_t_1().border_color(line))
            .child(card)
    }));
    div()
        .group(id)
        .relative()
        .mt_2()
        .mb_2()
        .rounded(crate::theme::radius())
        .border_1()
        .border_color(line)
        .overflow_hidden()
        .child(widgets::nested_scroll(area, &scroll))
        .child(crate::ui::scrollbar(&scroll, id, theme))
}

pub fn browser(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let status = view.voice.catalog.status.clone()?;
    let row = Row::new(t("Models"));
    if status["supported"] != true {
        return Some(row.description(deaf_text(&status)).render(theme));
    }
    let models = view.voice.catalog.models.clone();
    let tier = status["benchmarkTier"].as_str();
    let toolbar = toolbar(view, &HEARING, &models, theme, window, cx);
    let Toolbar {
        row: toolbar,
        query,
        picked,
        sort,
        downloaded_only,
    } = toolbar;
    let wanted: Vec<&str> = picked.iter().map(String::as_str).collect();
    let roles = recommend(models.iter(), &wanted, tier);
    let filter = Filter {
        query: &query,
        languages: &picked,
        downloaded_only,
        sort,
        tier,
    };
    let kept = filtered(&models, &filter, &roles);
    let cards: Vec<AnyElement> = kept
        .iter()
        .map(|model| {
            let role = roles.iter().find(|(id, _)| model["id"] == **id);
            let role = role.map(|(_, role)| *role);
            card(view, model, &picked, tier, role, theme, cx)
        })
        .collect();
    let list = shelf_list(view, "voice-models", cards, false, theme);
    let host = view.host.read(cx);
    let place = voice::handle(cx).map(|voice| voice.read(cx).place().clone());
    let id = place.and_then(|place| place.environment.or(place.here));
    let machine = id.and_then(|id| host.machine_by_id(&id));
    let links = status["supportsModelLinking"] == true
        && machine.is_some_and(|machine| machine.may("filesystem:read"));
    let form = links.then(|| link_form(view, theme, window, cx));
    let reference = if tier == Some("cpu") { "CPU" } else { "GPU" };
    let description = tr!(
        "Grades and seconds per 30 s use Handy’s reference {tier}, not your hardware. Select languages for balanced recommendations.",
        tier = reference
    );
    Some(
        row.description(description)
            .children(div().child(toolbar).child(list).children(form))
            .render(theme),
    )
}

/// `--secondary`.
fn secondary(theme: &Theme) -> gpui_kit::Hsla {
    if theme.is_dark() {
        gpui_kit::white().opacity(0.03)
    } else {
        gpui_kit::rgb(0xfa_fa_fa).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn models_are_narrowed_and_ordered_as_asked() {
        let model = |id: &str, size: u32, codes: &[&str], state: &str, error: f64| {
            json!({
                "id": id, "name": id, "description": "", "size": size, "languages": codes,
                "state": state, "active": false,
                "benchmark": {
                    "accuracy": {"pl": {"grade": "A", "errorPercent": error}},
                    "secondsPer30s": {"cpu": size, "gpu": null},
                },
            })
        };
        let models = [
            model("big", 3, &["en", "pl"], "downloadable", 2.),
            model("small", 1, &["en"], "installed", 9.),
            model("wide", 2, &["pl", "en"], "installed", 5.),
        ];
        let polish = ["pl".to_owned()];
        let ids = |filter: Filter| -> Vec<String> {
            let kept = filtered(&models, &filter, &[]);
            kept.iter()
                .map(|m| m["id"].as_str().unwrap().into())
                .collect()
        };
        let filter = |sort, languages| Filter {
            query: "",
            languages,
            downloaded_only: false,
            sort,
            tier: Some("cpu"),
        };
        assert_eq!(
            ids(filter(Sort::Recommended, &[])),
            ["small", "wide", "big"]
        );
        assert_eq!(ids(filter(Sort::Accuracy, &polish)), ["big", "wide"]);
        assert_eq!(ids(filter(Sort::Speed, &[])), ["small", "wide", "big"]);
        let only = Filter {
            query: "WI",
            downloaded_only: true,
            ..filter(Sort::Size, &[])
        };
        assert_eq!(ids(only), ["wide"]);
        assert_eq!(spoken(&models, &polish), ["pl", "en"]);
    }
}
