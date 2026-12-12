//! The composer (`chat/ChatComposer.tsx`, `ComposerSurface.tsx`, `ComposerPrimaryActions.tsx`,
//! `ProviderModelPicker.tsx`): a multi-line prompt, the provider/model picker, send or stop,
//! and the pending question's options above it.

use std::collections::HashMap;

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    deferred, div, px,
};
use serde_json::{Map, Value};
use t3_client::t3_protocol::common::{ModelSelection, OptionValue, RuntimeMode};
use t3_client::t3_protocol::config::{
    ProviderOptionDescriptor, ServerProvider, ServerProviderModel,
};
use t3_client::t3_protocol::thread::{TurnItemBody, UserInputQuestion};

use crate::session::{Selection, SelectionChanged, Session};
use crate::theme::{CONTENT_MAX_WIDTH, RADIUS, RADIUS_2XL, Theme};
use crate::ui::{icon, provider_icon, theme};

const PLACEHOLDER: &str = "Ask anything. @ files, $ skills, / commands";
const APPROVAL_PLACEHOLDER: &str = "Send a message to decline and redirect the agent";
const QUESTION_PLACEHOLDER: &str = "Type your answer";
const CHOOSE_PLACEHOLDER: &str = "Choose an option above";
const CHOSEN_PLACEHOLDER: &str =
    "Type your own answer, or leave this blank to use the selected option";

pub struct Composer {
    session: Entity<Session>,
    input: Entity<TextareaState>,
    picker_search: Entity<InputState>,
    placeholder: &'static str,
    /// The model the next send uses; reset to the thread's when the thread changes.
    model: Option<ModelSelection>,
    picker_open: bool,
    /// The provider tab the picker shows.
    picker_provider: Option<String>,
    /// Question id → chosen answer, for the pending question.
    choices: HashMap<String, String>,
    _subscriptions: Vec<Subscription>,
}

impl Composer {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 9)
                .submit_on_enter(true)
                .placeholder(PLACEHOLDER)
        });
        let picker_search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search models..."));
        let thread = session.read(cx).thread.clone();
        let subscriptions =
            vec![
                cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::PressEnter { shift: false, .. } => this.submit(window, cx),
                        InputEvent::Change => cx.notify(),
                        _ => {}
                    }
                }),
                cx.subscribe(&picker_search, |_, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                }),
                cx.subscribe(&session, |this, _, _: &SelectionChanged, cx| {
                    this.model = None;
                    this.choices.clear();
                    this.picker_open = false;
                    cx.notify();
                }),
                cx.observe(&session, |_, _, cx| cx.notify()),
                cx.observe(&thread, |_, _, cx| cx.notify()),
            ];
        Self {
            session,
            input,
            picker_search,
            placeholder: PLACEHOLDER,
            model: None,
            picker_open: false,
            picker_provider: None,
            choices: HashMap::new(),
            _subscriptions: subscriptions,
        }
    }

    #[cfg(debug_assertions)]
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    pub fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
    }

    /// The model the next send uses: the user's pick, else the open thread's, else the first
    /// usable provider's default.
    pub fn effective_model(&self, cx: &App) -> Option<ModelSelection> {
        if let Some(model) = &self.model {
            return Some(model.clone());
        }
        let session = self.session.read(cx);
        if let Selection::Thread(_) = session.selection
            && let Some(detail) = &session.thread.read(cx).detail
            && session
                .usable_providers()
                .any(|provider| provider.instance_id == detail.thread.model_selection.instance_id)
        {
            return Some(detail.thread.model_selection.clone());
        }
        let provider = session.usable_providers().next()?;
        let model = provider
            .models
            .iter()
            .find(|model| model.is_default == Some(true))
            .or_else(|| provider.models.first())?;
        Some(ModelSelection::new(&provider.instance_id, &model.slug))
    }

    pub fn select_model(&mut self, model: ModelSelection, cx: &mut Context<Self>) {
        self.model = Some(model);
        cx.notify();
    }

    pub fn set_picker_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.picker_open = open;
        if open {
            self.picker_provider = self.effective_model(cx).map(|model| model.instance_id);
        }
        cx.notify();
    }

    /// Picks the answer for one question (option `value ?? label`).
    pub fn choose(&mut self, question_id: String, value: String, cx: &mut Context<Self>) {
        self.choices.insert(question_id, value);
        cx.notify();
    }

    fn pending_question(&self, cx: &App) -> Option<(String, Vec<UserInputQuestion>)> {
        let model = self.session.read(cx).thread.read(cx);
        let (request, item) = model.detail.as_ref()?.pending_question()?;
        match &item.body {
            TurnItemBody::UserInputRequest { questions, .. } => {
                Some((request.id.clone(), questions.clone()))
            }
            _ => None,
        }
    }

    fn pending_approval(&self, cx: &App) -> bool {
        let model = self.session.read(cx).thread.read(cx);
        model.detail.as_ref().is_some_and(|detail| {
            detail
                .pending_cards()
                .any(|(request, _)| !request.is_question())
        })
    }

    fn is_running(&self, cx: &App) -> bool {
        let model = self.session.read(cx).thread.read(cx);
        model.busy
            || model
                .detail
                .as_ref()
                .is_some_and(|d| d.active_run().is_some())
    }

    /// Enter or the primary button: answer the pending question, or send the prompt.
    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().trim().to_owned();
        if let Some((request_id, questions)) = self.pending_question(cx) {
            let mut answers = Map::new();
            for question in &questions {
                let answer = self
                    .choices
                    .get(&question.id)
                    .cloned()
                    .or_else(|| (!text.is_empty()).then(|| text.clone()));
                let Some(answer) = answer else {
                    return;
                };
                answers.insert(question.id.clone(), Value::String(answer));
            }
            self.choices.clear();
            self.set_text("", window, cx);
            self.session
                .update(cx, |session, cx| session.answer(request_id, answers, cx));
            return;
        }
        if text.is_empty() {
            return;
        }
        let model = self.effective_model(cx);
        self.set_text("", window, cx);
        self.session
            .update(cx, |session, cx| session.send(text, model, cx));
    }

    pub fn interrupt(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, Session::interrupt);
    }

    /// `(provider, model)` for a selection, from the server's catalog.
    fn catalog<'a>(
        session: &'a Session,
        selection: &ModelSelection,
    ) -> Option<(&'a ServerProvider, &'a ServerProviderModel)> {
        let provider = session
            .providers
            .iter()
            .find(|provider| provider.instance_id == selection.instance_id)?;
        let model = provider
            .models
            .iter()
            .find(|model| model.slug == selection.model)?;
        Some((provider, model))
    }

    fn question_banner(
        &self,
        questions: &[UserInputQuestion],
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let mut banner = div()
            .flex()
            .flex_col()
            .mx(px(12.))
            .pb(px(16.))
            .rounded_t(RADIUS_2XL)
            .border_1()
            .border_b_0()
            .border_color(theme.border)
            .bg(theme.card);
        for (number, question) in questions.iter().enumerate() {
            let chosen = self.choices.get(&question.id);
            banner = banner
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_4()
                        .py(px(6.))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(div().flex_1().child(question.header.clone()))
                        .child(icon("chevron-down", px(14.), theme.muted_foreground))
                        .when(questions.len() > 1, |row| {
                            row.child(format!("{}/{}", number + 1, questions.len()))
                        }),
                )
                .child(
                    div()
                        .pl_6()
                        .pr_4()
                        .pb_1()
                        .text_sm()
                        .line_height(px(22.75))
                        .text_color(theme.foreground.opacity(0.85))
                        .child(question.question.clone()),
                );
            let mut options = div().flex().flex_col().pl(px(16.)).pr_4();
            for (index, option) in question.options.iter().enumerate() {
                let value = option.value.clone().unwrap_or_else(|| option.label.clone());
                let selected = chosen == Some(&value);
                let question_id = question.id.clone();
                let hover = theme.muted.opacity(0.3);
                options = options.child(
                    div()
                        .id(SharedString::from(format!(
                            "option-{}-{index}",
                            question.id
                        )))
                        .flex()
                        .items_start()
                        .gap(px(10.))
                        .rounded(px(6.))
                        .py(px(6.))
                        .pl_2()
                        .pr_2()
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .text_color(if selected {
                            theme.foreground
                        } else {
                            theme.foreground.opacity(0.7)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.choose(question_id.clone(), value.clone(), cx);
                        }))
                        .child(radio(selected, theme))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(option.label.clone()),
                                )
                                .children(
                                    (!option.description.is_empty()
                                        && option.description != option.label)
                                        .then(|| {
                                            div()
                                                .text_xs()
                                                .text_color(theme.secondary_label)
                                                .child(option.description.clone())
                                        }),
                                ),
                        )
                        .child(kbd(&(index + 1).to_string(), theme)),
                );
            }
            banner = banner.child(options);
        }
        banner.into_any_element()
    }

    fn model_picker(&self, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let session = self.session.read(cx);
        let current = self.effective_model(cx);
        let tab = self
            .picker_provider
            .clone()
            .or_else(|| current.as_ref().map(|model| model.instance_id.clone()));
        let query = self.picker_search.read(cx).value().trim().to_lowercase();
        let hover = theme.foreground.opacity(0.09);

        let mut rail = div()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .w(px(44.))
            .p_1()
            .bg(theme.muted.opacity(0.3))
            .border_r_1()
            .border_color(theme.border.opacity(0.7))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(35.))
                    .child(icon("star", px(18.), theme.foreground)),
            )
            .child(div().w(px(24.)).h(px(1.)).my_1().bg(theme.border));
        for provider in session.usable_providers() {
            let selected = tab.as_deref() == Some(provider.instance_id.as_str());
            let id = provider.instance_id.clone();
            rail = rail.child(
                div()
                    .id(SharedString::from(format!("rail-{id}")))
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(35.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .when(selected, |item| item.bg(theme.foreground.opacity(0.1)))
                    .hover(move |style| style.bg(hover))
                    .child(provider_icon(
                        &provider.instance_id,
                        session,
                        px(20.),
                        theme,
                    ))
                    .when(selected, |item| {
                        item.child(
                            div()
                                .absolute()
                                .right(px(-5.))
                                .top(px(7.5))
                                .w(px(3.))
                                .h(px(20.))
                                .rounded_full()
                                .bg(theme.primary),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.picker_provider = Some(id.clone());
                        cx.notify();
                    })),
            );
        }
        rail = rail.child(div().flex_1()).child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(35.))
                .child(icon("plus", px(18.), theme.muted_foreground)),
        );

        let provider = tab
            .as_deref()
            .and_then(|id| session.providers.iter().find(|p| p.instance_id == id));
        let mut rows = div()
            .id("model-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_3()
            .py_2()
            .gap(px(5.));
        if let Some(provider) = provider {
            for model in provider
                .models
                .iter()
                .filter(|model| query.is_empty() || model.name.to_lowercase().contains(&query))
            {
                let selection = ModelSelection::new(&provider.instance_id, &model.slug);
                let selected = current.as_ref().is_some_and(|current| {
                    current.instance_id == selection.instance_id && current.model == selection.model
                });
                rows = rows.child(
                    div()
                        .id(SharedString::from(format!(
                            "model-{}-{}",
                            provider.instance_id, model.slug
                        )))
                        .flex()
                        .items_center()
                        .gap_2()
                        .h(px(31.))
                        .px_2()
                        .rounded(px(4.))
                        .text_sm()
                        .cursor_pointer()
                        .when(selected, |row| row.bg(hover))
                        .hover(move |style| style.bg(hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_model(selection.clone(), cx);
                        }))
                        .child(provider_icon(
                            &provider.instance_id,
                            session,
                            px(16.),
                            theme,
                        ))
                        .child(div().truncate().child(model.name.clone()))
                        .children(selected.then(|| icon("check", px(14.), theme.muted_foreground)))
                        .child(div().flex_1())
                        .child(icon("star", px(14.), theme.muted_foreground)),
                );
            }
        }
        let list = div()
            .flex()
            .flex_col()
            .w(px(310.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .mx_3()
                    .mt_2()
                    .h(px(33.))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(icon("search", px(16.), theme.muted_foreground))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.picker_search).appearance(false)),
                    ),
            )
            .child(rows);

        let effort = current
            .as_ref()
            .and_then(|selection| Self::catalog(session, selection))
            .and_then(|(_, model)| effort_descriptor(model).map(|options| (model, options)));
        let model_short = current
            .as_ref()
            .and_then(|selection| Self::catalog(session, selection))
            .map(|(provider, model)| {
                crate::model_name::trigger_name(
                    &model.name,
                    model.short_name.as_deref(),
                    &provider.driver,
                )
            })
            .unwrap_or_default();
        let mut effort_column = div()
            .flex()
            .flex_col()
            .w(px(188.))
            .border_l_1()
            .border_color(theme.border.opacity(0.7))
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(40.))
                    .mx_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(match &effort {
                                Some((_, (label, _))) => label.clone(),
                                None => "Effort".into(),
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(model_short),
                    ),
            );
        match effort {
            Some((_, (_, options))) => {
                let chosen = current.as_ref().and_then(chosen_effort);
                let mut list = div().flex().flex_col().p_2();
                for (id, label, is_default) in options {
                    let selected = chosen.as_deref().map_or(is_default, |chosen| chosen == id);
                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .h(px(33.))
                            .px_2()
                            .text_sm()
                            .child(div().flex_1().child(label))
                            .children(selected.then(|| icon("check", px(14.), theme.foreground))),
                    );
                }
                effort_column = effort_column.child(list);
            }
            None => {
                effort_column = effort_column.child(
                    div()
                        .px_4()
                        .py_3()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child("No effort levels"),
                );
            }
        }

        div()
            .id("model-picker")
            .flex()
            .flex_col()
            .w(px(541.))
            .h(px(384.))
            .rounded(RADIUS)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .overflow_hidden()
            .shadow_lg()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.picker_open = false;
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(rail)
                    .child(list)
                    .child(effort_column),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .items_center()
                    .h(px(47.))
                    .px_4()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(icon("shield-off", px(14.), theme.muted_foreground))
                            .child("Full access")
                            .child(icon("chevron-up", px(12.), theme.muted_foreground)),
                    ),
            )
            .into_any_element()
    }
}

/// One effort option: `(id, label, is_default)`.
type EffortOption = (String, String, bool);

/// The model's effort picker: header label and options.
fn effort_descriptor(model: &ServerProviderModel) -> Option<(String, Vec<EffortOption>)> {
    model
        .capabilities
        .as_ref()?
        .option_descriptors
        .as_ref()?
        .iter()
        .find_map(|descriptor| match descriptor {
            ProviderOptionDescriptor::Select {
                id, label, options, ..
            } if id == "reasoningEffort" || id == "effort" => Some((
                label.clone(),
                options
                    .iter()
                    .map(|option| {
                        (
                            option.id.clone(),
                            option.label.clone(),
                            option.is_default == Some(true),
                        )
                    })
                    .collect(),
            )),
            _ => None,
        })
}

fn chosen_effort(selection: &ModelSelection) -> Option<String> {
    selection.options.as_ref()?.iter().find_map(|option| {
        match (&option.value, option.id.as_str()) {
            (OptionValue::String(value), "reasoningEffort" | "effort") => Some(value.clone()),
            _ => None,
        }
    })
}

fn radio(selected: bool, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .mt(px(2.))
        .size(px(16.))
        .rounded_full()
        .border_1()
        .border_color(if selected {
            theme.primary
        } else {
            theme.foreground.opacity(0.55)
        })
        .when(selected, |radio| radio.bg(theme.primary))
        .children(selected.then(|| {
            div()
                .size(px(6.))
                .rounded_full()
                .bg(theme.primary_foreground)
        }))
        .into_any_element()
}

fn kbd(text: &str, theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .min_w(px(20.))
        .h(px(20.))
        .flex()
        .items_center()
        .justify_center()
        .px_1()
        .rounded(px(4.))
        .bg(theme.muted)
        .border_1()
        .border_color(theme.border)
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(text.to_owned())
        .into_any_element()
}

fn ghost_icon_button(
    id: &'static str,
    name: &'static str,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(28.))
        .rounded(RADIUS)
        .hover(move |style| style.bg(hover))
        .child(icon(name, px(16.), theme.muted_foreground))
}

fn stop_button(theme: &Theme, cx: &Context<Composer>) -> AnyElement {
    let destructive = theme.destructive;
    div()
        .id("stop")
        .flex()
        .items_center()
        .justify_center()
        .size(px(32.))
        .rounded_full()
        .bg(destructive.opacity(0.9))
        .cursor_pointer()
        .hover(move |style| style.bg(destructive))
        .on_click(cx.listener(|this, _, _, cx| this.interrupt(cx)))
        .child(div().size(px(8.)).rounded(px(1.5)).bg(gpui_kit::white()))
        .into_any_element()
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let question = self.pending_question(cx);
        let placeholder = if let Some((_, questions)) = &question {
            let has_options = questions.iter().any(|q| !q.options.is_empty());
            let chosen = questions.iter().any(|q| self.choices.contains_key(&q.id));
            match (has_options, chosen) {
                (false, _) => QUESTION_PLACEHOLDER,
                (true, false) => CHOOSE_PLACEHOLDER,
                (true, true) => CHOSEN_PLACEHOLDER,
            }
        } else if self.pending_approval(cx) {
            APPROVAL_PLACEHOLDER
        } else {
            PLACEHOLDER
        };
        if placeholder != self.placeholder {
            self.placeholder = placeholder;
            self.input.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx);
            });
        }
        let session = self.session.read(cx);
        if session.selection == Selection::None {
            return div().into_any_element();
        }
        let notice = session.notice.clone();
        let running = self.is_running(cx);
        let has_text = !self.input.read(cx).value().trim().is_empty();
        let selection = self.effective_model(cx);
        let catalog = selection
            .as_ref()
            .and_then(|selection| Self::catalog(session, selection));
        let supervised = matches!(session.selection, Selection::Thread(_))
            && session
                .thread
                .read(cx)
                .detail
                .as_ref()
                .is_some_and(|detail| detail.thread.runtime_mode == RuntimeMode::ApprovalRequired);

        let primary: AnyElement = if let Some((_, questions)) = &question {
            let ready = questions
                .iter()
                .all(|q| self.choices.contains_key(&q.id) || has_text);
            let label = if questions.len() > 1 {
                "Submit all"
            } else {
                "Submit"
            };
            let hover = theme.primary_hover;
            div()
                .id("submit-answer")
                .flex()
                .items_center()
                .h(px(28.))
                .px_4()
                .rounded_full()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .bg(theme.primary)
                .text_color(theme.primary_foreground)
                .when_else(
                    ready,
                    |pill| pill.cursor_pointer().hover(move |style| style.bg(hover)),
                    |pill| pill.opacity(0.5),
                )
                .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
                .child(label)
                .into_any_element()
        } else if running && !has_text {
            stop_button(&theme, cx)
        } else {
            let hover = theme.primary_hover;
            div()
                .id("send")
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.))
                .rounded_full()
                .bg(theme.primary)
                .when_else(
                    has_text,
                    |button| button.cursor_pointer().hover(move |style| style.bg(hover)),
                    |button| button.opacity(0.5),
                )
                .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
                .child(icon("arrow-up", px(14.), theme.primary_foreground))
                .into_any_element()
        };
        // A question keeps the stop button beside its submit pill.
        let stop = (question.is_some() && running).then(|| stop_button(&theme, cx));

        let hover = theme.accent;
        let (model_name, effort_label) = match catalog {
            Some((provider, model)) => {
                let name = crate::model_name::trigger_name(
                    &model.name,
                    model.short_name.as_deref(),
                    &provider.driver,
                );
                let effort = effort_descriptor(model).and_then(|(_, options)| {
                    let chosen = selection.as_ref().and_then(chosen_effort);
                    options
                        .into_iter()
                        .find(|(id, _, is_default)| {
                            chosen.as_deref().map_or(*is_default, |chosen| chosen == id)
                        })
                        .map(|(_, label, _)| label)
                });
                (name, effort)
            }
            None => (
                selection
                    .as_ref()
                    .map_or_else(|| "No model".into(), |s| s.model.clone()),
                None,
            ),
        };
        let picker_trigger =
            div()
                .id("model-trigger")
                .flex()
                .items_center()
                .gap(px(6.))
                .h(px(28.))
                .px_2()
                .rounded(RADIUS)
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground.opacity(0.8))
                .cursor_pointer()
                .when(self.picker_open, |trigger| trigger.bg(hover))
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(|this, _, _, cx| {
                    let open = !this.picker_open;
                    this.set_picker_open(open, cx);
                }))
                .children(selection.as_ref().map(|selection| {
                    provider_icon(&selection.instance_id, session, px(16.), &theme)
                }))
                .child(div().max_w(px(224.)).truncate().child(model_name))
                .children(effort_label.map(|effort| {
                    div()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(theme.muted_foreground)
                        .child(effort)
                }));

        let card =
            div()
                .flex()
                .flex_col()
                .rounded(RADIUS_2XL)
                .border_1()
                .border_color(if theme.is_dark() {
                    theme.foreground.opacity(0.05)
                } else {
                    theme.foreground.opacity(0.08)
                })
                .bg(theme.card)
                .when(theme.shadow, Styled::shadow_sm)
                .child(
                    div()
                        .px_4()
                        .pt_4()
                        .pb_2()
                        .text_sm()
                        .child(Textarea::new(&self.input).appearance(false).bordered(false)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .px_2()
                        .pb_2()
                        .when(question.is_none(), |row| {
                            row.child(ghost_icon_button("attach", "paperclip", &theme))
                        })
                        .child(div().flex_1())
                        .child(div().relative().child(picker_trigger).children(
                            self.picker_open.then(|| {
                                deferred(
                                    div()
                                        .absolute()
                                        .bottom(px(32.))
                                        .right_0()
                                        .child(self.model_picker(&theme, cx)),
                                )
                                .with_priority(1)
                            }),
                        ))
                        .when(supervised, |row| {
                            row.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .h(px(28.))
                                    .px_2()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground.opacity(0.8))
                                    .child(icon("lock", px(16.), theme.muted_foreground))
                                    .child("Supervised"),
                            )
                        })
                        .child(div().w(px(4.)))
                        .child(ghost_icon_button("voice", "mic", &theme))
                        .child(div().w(px(8.)))
                        .child(primary)
                        .children(stop.map(|stop| div().ml_2().child(stop))),
                );

        div()
            .flex()
            .w_full()
            .justify_center()
            .px(px(48.))
            .pb(px(20.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_w(CONTENT_MAX_WIDTH)
                    .children(notice.map(|notice| {
                        div()
                            .mb_2()
                            .px_3()
                            .py_2()
                            .rounded(RADIUS)
                            .bg(theme.destructive.opacity(0.12))
                            .text_xs()
                            .text_color(theme.error_foreground)
                            .child(notice)
                    }))
                    .children(
                        question
                            .as_ref()
                            .map(|(_, questions)| self.question_banner(questions, &theme, cx)),
                    )
                    .child(card),
            )
            .into_any_element()
    }
}
