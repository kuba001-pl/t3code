//! A theme extension's card (`CustomThemeCollectionCard`): the variant each appearance uses, the
//! others in an arc over it, and the dialog that removes some of them.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, img, px, relative,
};
use serde_json::Value;

use super::appearance::{Card, assign, card_actions, orb_image, remove};
use super::wizard;
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::{SettingsView, widgets};
use crate::theme::{Appearance, Theme, radius, radius_xl};
use crate::theme_palette as palette;
use crate::ui::{Tipped, icon};

const OPEN: &str = "theme-arc";

fn shown_key(collection: &str) -> String {
    format!("theme-variant:{collection}")
}

/// `collectionVariantLabels`: the labels without the words they all begin with.
fn short_labels(labels: &[&str]) -> Vec<String> {
    let words: Vec<Vec<&str>> = labels
        .iter()
        .map(|label| label.split_whitespace().collect())
        .collect();
    let first = &words[0];
    let shared = first
        .iter()
        .enumerate()
        .position(|(at, word)| {
            words.iter().any(|other| {
                other
                    .get(at)
                    .is_none_or(|other| other.to_lowercase() != word.to_lowercase())
            })
        })
        .unwrap_or(first.len().saturating_sub(1));
    words
        .iter()
        .zip(labels)
        .map(|(words, label)| {
            let short = words.get(shared..).unwrap_or_default().join(" ");
            if short.is_empty() {
                (*label).to_owned()
            } else {
                short
            }
        })
        .collect()
}

/// `ThemePreviewCircle` at `size`, its 2px edge scaled with it.
fn circle(saved: &Value, mode: Appearance, size: f32, theme: &Theme) -> gpui_kit::Div {
    let colors = palette::colors_for(saved, mode).unwrap_or_default();
    div()
        .flex_none()
        .size(px(size))
        .rounded_full()
        .border(dp(2. * size / 56.))
        .border_color(theme.background)
        .overflow_hidden()
        .child(
            img(orb_image(&colors, mode == Appearance::Dark))
                .size_full()
                .rounded_full(),
        )
}

pub fn card(
    view: &SettingsView,
    themes: &[Card],
    owners: &[Option<String>; 2],
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let saved = |at: usize| themes[at].saved.as_ref().unwrap_or(&Value::Null);
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let collection = text(&saved(0)["collection"]["id"]);
    let title = text(&saved(0)["collection"]["label"]);
    let uses = |at: usize, mode: Appearance| {
        owners[usize::from(mode == Appearance::Dark)] == themes[at].id
    };
    let both = [Appearance::Light, Appearance::Dark];
    let shown = view
        .scratch
        .get(&shown_key(&collection))
        .and_then(Value::as_u64)
        .map(|at| at as usize)
        .or_else(|| (0..themes.len()).find(|at| both.iter().any(|mode| uses(*at, *mode))))
        .unwrap_or(0)
        .min(themes.len() - 1);
    let labels: Vec<&str> = themes.iter().map(|card| card.label.as_str()).collect();
    let labels = short_labels(&labels);
    let open = view.scratch.get(OPEN).and_then(Value::as_str);

    let mut stage = div()
        .id(SharedString::from(format!("theme-arc-{collection}")))
        .relative()
        .h(dp(80.))
        .on_hover(cx.listener(|this, over: &bool, _, cx| {
            if !over && this.scratch.remove(OPEN).is_some() {
                cx.notify();
            }
        }));
    let mut defaults = Vec::new();
    for mode in both {
        let options: Vec<usize> = (0..themes.len())
            .filter(|at| themes[*at].modes().contains(&mode))
            .collect();
        let Some(first) = options.first().copied() else {
            continue;
        };
        defaults.push((themes[first].id.clone(), mode));
        let picked = options
            .iter()
            .copied()
            .find(|at| uses(*at, mode))
            .unwrap_or(first);
        let active = uses(picked, mode);
        let (key, name, glyph, root) = match mode {
            Appearance::Light => ("light", t("Light"), "sun", -52.),
            Appearance::Dark => ("dark", t("Dark"), "moon", 52.),
        };
        let arc = format!("{collection}:{key}");
        let is_open = open == Some(arc.as_str()) && options.len() > 1;
        let choose = |at: usize| {
            let (id, shown) = (themes[at].id.clone(), shown_key(&collection));
            cx.listener(
                move |this: &mut SettingsView, _: &gpui_kit::ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.scratch.insert(shown.clone(), Value::from(at));
                    assign(id.clone(), mode, cx);
                },
            )
        };
        stage = stage
            .child(
                div()
                    .id(key)
                    .absolute()
                    .left(relative(0.5))
                    .ml(px(root - 28.))
                    .top_2()
                    .size(dp(56.))
                    .cursor_pointer()
                    .tip(format!("{name}: {}", labels[picked]))
                    .on_click(choose(picked))
                    .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                        if *over {
                            this.scratch.insert(OPEN.into(), Value::from(arc.as_str()));
                            cx.notify();
                        }
                    }))
                    .child(circle(saved(picked), mode, 56., theme))
                    .when(active, |orb| {
                        orb.child(
                            div()
                                .absolute()
                                .inset_0()
                                .rounded_full()
                                .border_2()
                                .border_color(theme.ring),
                        )
                        .child(
                            div()
                                .absolute()
                                .right(dp(-2.))
                                .bottom(dp(-2.))
                                .size(dp(16.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .border_1()
                                .border_color(widgets::fade(theme.border, 0.7))
                                .bg(theme.background)
                                .child(icon(glyph, dp(10.), theme.foreground)),
                        )
                    }),
            )
            .child(
                div()
                    .absolute()
                    .bottom_0()
                    .left(relative(0.5))
                    .ml(px(root - 48.))
                    .w(dp(96.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .text_size(dp(11.))
                    .line_height(dp(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(div().min_w_0().truncate().child(labels[picked].clone()))
                    .when(options.len() > 1, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .rounded_full()
                                .bg(theme.muted)
                                .px_1()
                                .text_size(dp(10.))
                                .line_height(dp(14.))
                                .text_color(theme.muted_foreground)
                                .child(format!("+{}", options.len() - 1)),
                        )
                    }),
            );
        if is_open {
            let last = (options.len() - 1) as f32;
            for (index, at) in options.iter().copied().enumerate() {
                let progress = index as f32 / last - 0.5;
                let used = uses(at, mode);
                stage = stage.child(
                    div()
                        .id(SharedString::from(format!("{key}-{index}")))
                        .absolute()
                        .left(relative(0.5))
                        .ml(px(root + progress * 68. - 14.))
                        .top(dp(4. + progress.abs() * 10.))
                        .size(dp(28.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(theme.background)
                        .occlude()
                        .cursor_pointer()
                        .border(dp(if used { 2. } else { 1. }))
                        .border_color(if used {
                            theme.ring
                        } else {
                            widgets::fade(theme.border, 0.7)
                        })
                        .tip(if key == "light" {
                            tr!("Use {label} for light mode", label = labels[at])
                        } else {
                            tr!("Use {label} for dark mode", label = labels[at])
                        })
                        .on_click(choose(at))
                        .child(circle(saved(at), mode, 24., theme)),
                );
            }
        }
    }
    let shown_card = &themes[shown];
    let actions = card_actions(shown_card, Some(collection.clone()), theme, cx);
    let hover = widgets::fade(theme.accent, 0.1);
    let reset = shown_key(&collection);
    div()
        .id(SharedString::from(format!("theme-card-{collection}")))
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .h(dp(126.))
        .rounded(radius_xl())
        .border_1()
        .border_color(widgets::fade(theme.border, 0.7))
        .bg(theme.card.opacity(0.6))
        .hover(move |style| style.bg(hover))
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| {
            for (id, mode) in &defaults {
                assign(id.clone(), *mode, cx);
            }
            this.scratch.insert(reset.clone(), Value::from(0));
        }))
        .child(stage)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .pl(dp(12.))
                .pr(dp(12.))
                .pt(dp(8.))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(title),
                )
                .child(actions),
        )
        .into_any_element()
}

/// Opens the dialog that asks which of a collection's themes to remove.
pub fn ask(view: &mut SettingsView, collection: &str, cx: &mut Context<SettingsView>) {
    view.scratch
        .insert("dialog-collection".into(), Value::from(collection));
    view.scratch
        .insert("dialog-picked".into(), Value::Array(Vec::new()));
    wizard::open(view, "theme-remove", cx);
}

fn picked(view: &SettingsView) -> Vec<Value> {
    view.scratch
        .get("dialog-picked")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

pub fn remove_dialog(
    view: &SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let collection = view
        .scratch
        .get("dialog-collection")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let themes = palette::collection(collection, cx);
    let label = themes
        .first()
        .and_then(|first| first["collection"]["label"].as_str())
        .unwrap_or_default()
        .to_owned();
    let chosen = picked(view);
    let tiles: Vec<AnyElement> = themes
        .iter()
        .map(|saved| {
            let id = saved["id"].clone();
            let checked = chosen.contains(&id);
            let hover = widgets::fade(theme.muted, 0.4);
            div()
                .id(SharedString::from(format!("remove-{id}")))
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h(dp(112.))
                .items_center()
                .justify_center()
                .gap_2()
                .p_3()
                .rounded(radius())
                .border_1()
                .border_color(if checked {
                    theme.ring
                } else {
                    widgets::fade(theme.border, 0.7)
                })
                .bg(if checked {
                    widgets::fade(theme.accent, 0.2)
                } else {
                    widgets::fade(theme.muted, 0.25)
                })
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut next = picked(this);
                    if checked {
                        next.retain(|other| *other != id);
                    } else {
                        next.push(id.clone());
                    }
                    this.scratch
                        .insert("dialog-picked".into(), Value::Array(next));
                    cx.notify();
                }))
                .child(
                    div()
                        .absolute()
                        .top_2()
                        .right_2()
                        .child(super::pairing_link::checkbox(checked, false, theme)),
                )
                .child(div().flex().min_h(dp(48.)).items_center().gap_1().children(
                    palette::modes(saved).into_iter().map(|mode| {
                        div()
                            .flex()
                            .size(dp(44.))
                            .items_center()
                            .justify_center()
                            .child(circle(saved, mode, 42., theme))
                    }),
                ))
                .child(
                    div()
                        .max_w_full()
                        .truncate()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(saved["label"].as_str().unwrap_or_default().to_owned()),
                )
                .into_any_element()
        })
        .collect();
    let mut rows = div().flex().flex_col().gap_2();
    let mut tiles = tiles.into_iter().peekable();
    while tiles.peek().is_some() {
        let pair: Vec<_> = tiles.by_ref().take(2).collect();
        let blank = pair.len() == 1;
        rows = rows.child(
            div()
                .flex()
                .gap_2()
                .children(pair)
                .when(blank, |row| row.child(div().flex_1().min_w_0())),
        );
    }
    let ready = !chosen.is_empty();
    let action = if ready {
        tr!("Remove selected ({count})", count = chosen.len())
    } else {
        t("Remove selected").into()
    };
    let faded = |color: gpui_kit::Hsla| {
        if ready {
            color
        } else {
            theme.background.blend(color.opacity(0.64))
        }
    };
    let fill = theme.destructive.opacity(0.9);
    let buttons = vec![
        widgets::outline_button("theme-remove-cancel", None, t("Cancel"), false, theme)
            .h(dp(32.))
            .px(dp(11.))
            .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
            .into_any_element(),
        div()
            .id("theme-remove-confirm")
            .flex()
            .items_center()
            .h(dp(32.))
            .px(dp(12.))
            .rounded(radius())
            .bg(faded(theme.destructive))
            .text_sm()
            .line_height(dp(20.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(faded(gpui_kit::white()))
            .when(ready, |button| {
                button
                    .cursor_pointer()
                    .hover(move |style| style.bg(fill))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        for id in chosen.iter().filter_map(Value::as_str) {
                            remove(id, cx);
                        }
                        wizard::close(this, cx);
                    }))
            })
            .child(action)
            .into_any_element(),
    ];
    wizard::alert_card(
        "theme-remove-dialog",
        512.,
        vec![
            div()
                .pb_3()
                .child(wizard::header(
                    &tr!("Remove themes from “{removeDialogCollectionLabel}”?", removeDialogCollectionLabel = label),
                    Some(
                        div()
                            .child(t("Select the variants you want to remove. You can restore them by importing the extension again."))
                            .into_any_element(),
                    ),
                    None,
                    theme,
                ))
                .into_any_element(),
            div()
                .id("theme-remove-list")
                .max_h(dp(288.))
                .overflow_y_scroll()
                .px_6()
                .pb_6()
                .child(rows)
                .into_any_element(),
            wizard::bordered_footer(buttons, theme),
        ],
        theme,
    )
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::short_labels;

    #[test]
    fn variants_drop_the_words_they_share() {
        assert_eq!(
            short_labels(&["Dracula Theme", "Dracula Theme Soft"]),
            ["Theme", "Theme Soft"]
        );
        assert_eq!(short_labels(&["Nord", "Nord"]), ["Nord", "Nord"]);
        assert_eq!(short_labels(&["One Dark", "Mocha"]), ["One Dark", "Mocha"]);
    }
}
