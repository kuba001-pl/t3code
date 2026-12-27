//! `TraitsPicker` beside a model picker in settings: the effort, speed and context a model runs
//! with.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, deferred, div,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::{OptionSelection, OptionValue};

use crate::composer::traits::{self, Kind, Trait, Ultrathink};
use crate::i18n::meaning;
use crate::menu;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::ui::{Tipped as _, icon};

/// `pickModelSelection`: the current model picked again keeps its options.
pub(super) fn pick(current: &Value, picked: Value) -> Value {
    let same = |key: &str| current[key] == picked[key];
    if same("instanceId") && same("model") {
        current.clone()
    } else {
        picked
    }
}

/// The options of a selection's model with the values it gives them.
fn options_of(session: &crate::session::Session, selection: &Value) -> Vec<Trait> {
    let instance = selection["instanceId"].as_str().unwrap_or_default();
    let model = (session.providers.iter())
        .find(|provider| provider.instance_id == instance)
        .and_then(|provider| {
            let mut models = provider.models.iter();
            models.find(|model| selection["model"] == model.slug.as_str())
        });
    let picked: Option<Vec<OptionSelection>> =
        serde_json::from_value(selection["options"].clone()).unwrap_or_default();
    model.map_or_else(Vec::new, |model| traits::of(model, picked.as_deref()))
}

impl SettingsView {
    /// The options' trigger and its list; none for a model without any.
    pub(super) fn model_options(
        &self,
        id: &str,
        selection: &Value,
        theme: &Theme,
        cx: &mut Context<Self>,
        save: impl Fn(&mut Self, Value, &mut Context<Self>) + Clone + 'static,
    ) -> Option<AnyElement> {
        let options = options_of(self.session.read(cx), selection);
        if options.is_empty() {
            return None;
        }
        let menu_id = SharedString::from(format!("{id}-options"));
        let open = self.open_menu.as_ref() == Some(&menu_id);
        let label = traits::suffix(&options, Ultrathink::No, false).detail;
        let trigger = widgets::field(theme, None)
            .id(menu_id.clone())
            .gap(dp(6.))
            .px(dp(8.))
            .cursor_pointer()
            .hover({
                let hover = theme.accent.opacity(0.5);
                move |trigger| trigger.bg(hover)
            })
            .child(icon("gauge", dp(16.), theme.muted_foreground))
            .child(div().line_height(dp(22.)).child(label.clone()))
            .when(!open, |trigger| trigger.tip(label))
            .on_click(cx.listener({
                let menu_id = menu_id.clone();
                move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx)
            }));
        let popup = open.then(|| {
            let mut rows: Vec<AnyElement> = Vec::new();
            let (selects, switches): (Vec<&Trait>, Vec<&Trait>) = options
                .iter()
                .partition(|option| matches!(option.kind, Kind::Select { .. }));
            for (at, option) in selects.into_iter().chain(switches).enumerate() {
                if at > 0 {
                    rows.push(menu::separator(theme).into_any_element());
                }
                rows.push(menu::group_label(option.label.clone(), theme).into_any_element());
                let shown = option.shown().map(str::to_owned);
                let choices: Vec<_> = match &option.kind {
                    Kind::Boolean(on) => [true, false]
                        .into_iter()
                        .map(|choice| {
                            let content = traits::state(choice).into_any_element();
                            let picked = (*on == Some(true)) == choice;
                            (OptionValue::Bool(choice), content, picked)
                        })
                        .collect(),
                    Kind::Select { .. } => option
                        .offered()
                        .map(|choice| {
                            let content = choice_text(choice, theme);
                            let picked = shown.as_ref() == Some(&choice.id);
                            (OptionValue::String(choice.id.clone()), content, picked)
                        })
                        .collect(),
                };
                for (index, (value, content, picked)) in choices.into_iter().enumerate() {
                    let mut next = selection.clone();
                    next["options"] = json!(traits::selections(&options, &option.id, &value));
                    let save = save.clone();
                    let row = SharedString::from(format!("{menu_id}-{at}-{index}"));
                    rows.push(
                        menu::radio_row(row, content, picked, theme)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_menu = None;
                                save(this, next.clone(), cx);
                                cx.notify();
                            }))
                            .into_any_element(),
                    );
                }
            }
            deferred(
                div().absolute().top(dp(32.)).left_0().child(
                    menu::surface(theme)
                        .id(SharedString::from(format!("{menu_id}-popup")))
                        .max_h(dp(320.))
                        .overflow_y_scroll()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                        .children(rows),
                ),
            )
            .with_priority(2)
        });
        Some(
            div()
                .relative()
                .flex_none()
                .child(trigger)
                .children(popup)
                .into_any_element(),
        )
    }
}

fn choice_text(choice: &traits::Choice, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(div().min_w_0().truncate().child(choice.label.clone()))
                // `Badge variant="outline" size="sm"`.
                .children(choice.is_default.then(|| {
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(dp(16.))
                        .px(dp(3.))
                        .rounded(dp(4.))
                        .border_1()
                        .border_color(theme.input)
                        .bg(widgets::field_bg(theme))
                        .text_size(dp(10.))
                        .line_height(dp(10.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(meaning(0x866b_2e7b_e243_3828, "Default"))
                })),
        )
        .children(choice.description.clone().map(|text| {
            div()
                .max_w(dp(224.))
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground.opacity(0.8))
                .child(text)
        }))
        .into_any_element()
}
