//! "Custom model prices" (`UsagePriceOverrides.tsx`): what models cost, and which count as
//! another, on the machines it applies to.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle, Focusable as _,
    FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Subscription, Window, deferred,
    div, px,
};
use serde_json::json;
use t3_client::t3_protocol::shell::ServerKey;

use super::price_table::{
    Changes, Draft, FIELDS, Target, alias_cell, changes, is_price_edit, price_cell,
};
use super::tabular;
use crate::dialog::{self, Dismissed};
use crate::i18n::t;
use crate::menu;
use crate::prefs::dp;
use crate::session::Session;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::ui::{Tipped as _, icon, theme};

const WIDTH: f32 = 896.;
/// `min-w-180`.
const TABLE: f32 = 720.;
const FAILED: &str = "Could not save. Try again.";

/// A cell's column: the model ID, its mapping, then the prices.
const MODEL: usize = 0;
const ALIAS: usize = 1;
const PRICE: usize = 2;

type Place = (String, usize);

struct Field {
    state: Entity<InputState>,
    /// The text before the edit that is checked.
    text: Rc<RefCell<String>>,
    hint: &'static str,
    _events: Subscription,
}

#[derive(Clone, PartialEq)]
enum Outcome {
    Saving,
    Saved,
    Failed(String),
}

/// `SaveAttempt`.
struct Attempt {
    drafts: Vec<Draft>,
    machines: Vec<(ServerKey, String, Outcome)>,
}

impl Attempt {
    fn failed(&self) -> bool {
        (self.machines.iter()).any(|(.., outcome)| matches!(outcome, Outcome::Failed(_)))
    }

    fn pending(&self) -> bool {
        (self.machines.iter()).any(|(.., outcome)| *outcome == Outcome::Saving)
    }

    fn set(&mut self, key: ServerKey, outcome: Outcome) {
        if let Some(entry) = self
            .machines
            .iter_mut()
            .find(|(machine, ..)| *machine == key)
        {
            entry.2 = outcome;
        }
    }
}

pub struct PriceDialog {
    session: Entity<Session>,
    picked: Option<HashSet<ServerKey>>,
    /// The models each machine has used.
    known: Vec<(ServerKey, String)>,
    drafts: Vec<Draft>,
    attempt: Option<Attempt>,
    next_row: usize,
    fields: HashMap<Place, Field>,
    /// The field that lists models under it, and the one of them the arrows are on.
    suggesting: Option<(Place, Option<usize>)>,
    list_open: bool,
    list: FocusHandle,
    /// Discard and Save.
    stops: [FocusHandle; 2],
}

impl EventEmitter<Dismissed> for PriceDialog {}

fn targets(session: &Session) -> Vec<Target> {
    (session.listed_machines().into_iter())
        .map(|machine| {
            let settings = &machine.server_settings;
            let held = |name: &str| settings.get(name).filter(|held| held.is_object()).cloned();
            Target {
                key: machine.key,
                label: machine.environment_label().to_owned(),
                prices: held("usagePriceOverrides"),
                aliases: held("usageModelAliases")
                    .filter(|_| machine.supports("usageModelAliases")),
                unavailable: if !machine.is_connected() {
                    Some(t("Offline"))
                } else if settings.is_null() {
                    Some(t("Prices not loaded"))
                } else if machine.may("settings:write") {
                    None
                } else if machine.grants.deny("settings:write") {
                    Some(t("Read-only access"))
                } else {
                    Some(t("Checking permissions…"))
                },
            }
        })
        .collect()
}

fn has_row(targets: &[Target], model: &str) -> bool {
    (targets.iter()).any(|target| target.models().any(|known| known == model))
}

/// What the table shows, from the machines' settings and the edits.
struct Sheet {
    all: Vec<Target>,
    selected: Vec<Target>,
    custom: BTreeSet<String>,
    rows: Vec<Draft>,
    staged: Vec<Draft>,
    /// By row, with those that keep quiet until a price is typed.
    errors: HashMap<String, Option<String>>,
}

impl PriceDialog {
    pub fn new(
        session: Entity<Session>,
        picked: Option<HashSet<ServerKey>>,
        known: Vec<(ServerKey, String)>,
        model: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        let mut dialog = Self {
            session,
            picked,
            known,
            drafts: Vec::new(),
            attempt: None,
            next_row: 0,
            fields: HashMap::new(),
            suggesting: None,
            list_open: false,
            list: cx.focus_handle(),
            stops: [cx.focus_handle(), cx.focus_handle()],
        };
        if let Some(model) = model {
            let selected = dialog.selected(targets(dialog.session.read(cx)));
            if !has_row(&selected, &model) {
                dialog.drafts.push(Draft {
                    id: "new:initial".into(),
                    model,
                    is_new: true,
                    ..Default::default()
                });
            }
        }
        window.focus(&dialog.list, cx);
        dialog
    }

    fn selected(&self, targets: Vec<Target>) -> Vec<Target> {
        let picked = |key| (self.picked.as_ref()).is_none_or(|picked| picked.contains(&key));
        (targets.into_iter())
            .filter(|target| picked(target.key))
            .collect()
    }

    fn sheet(&self, cx: &Context<Self>) -> Sheet {
        let all = targets(self.session.read(cx));
        let selected = self.selected(all.clone());
        let custom: BTreeSet<String> = (selected.iter())
            .flat_map(|target| target.models().cloned())
            .collect();
        let new = || self.drafts.iter().filter(|draft| draft.is_new);
        let saved = custom
            .iter()
            .filter(|model| {
                self.attempt.is_none() || !new().any(|draft| draft.model.trim() == **model)
            })
            .map(|model| {
                let id = format!("model:{model}");
                let draft = self.drafts.iter().find(|draft| draft.id == id);
                draft.cloned().unwrap_or_else(|| Draft {
                    id,
                    model: model.clone(),
                    ..Default::default()
                })
            });
        let rows = saved.chain(new().cloned()).collect();
        let staged: Vec<Draft> = (self.drafts.iter())
            .filter(|draft| !draft.is_empty())
            .cloned()
            .collect();
        let mut errors: HashMap<String, Option<String>> = (selected.iter())
            .filter(|target| target.unavailable.is_none() && target.prices.is_some())
            .flat_map(|target| changes(target, &staged).errors)
            .map(|(id, error)| (id, Some(error)))
            .collect();
        for draft in staged.iter().filter(|draft| draft.is_new) {
            let model = draft.model.trim();
            let again = || {
                custom.contains(model)
                    || (self.drafts.iter())
                        .any(|other| other.id != draft.id && other.model.trim() == model)
            };
            if model.is_empty() {
                errors.insert(draft.id.clone(), Some(t("Enter a model ID.").into()));
            } else if self.attempt.is_none() && again() {
                let error = t("This model already has a row. Edit its prices there.");
                errors.insert(draft.id.clone(), Some(error.into()));
            } else if draft.only_model()
                && let Some(error) = errors.get_mut(&draft.id)
            {
                *error = None;
            }
        }
        Sheet {
            all,
            selected,
            custom,
            rows,
            staged,
            errors,
        }
    }

    fn pending(&self) -> bool {
        self.attempt.as_ref().is_some_and(Attempt::pending)
    }

    fn locked(&self) -> bool {
        (self.attempt.as_ref()).is_some_and(|attempt| attempt.pending() || attempt.failed())
    }

    fn select(&mut self, picked: Option<HashSet<ServerKey>>, cx: &mut Context<Self>) {
        self.picked = picked;
        let selected = self.selected(targets(self.session.read(cx)));
        (self.drafts)
            .retain(|draft| !draft.only_model() || !has_row(&selected, draft.model.trim()));
        self.attempt = None;
        cx.notify();
    }

    fn update(&mut self, draft: Draft, cx: &mut Context<Self>) {
        self.attempt = None;
        let at = self.drafts.iter().position(|known| known.id == draft.id);
        match at {
            // Edited back to what is saved.
            Some(at) if !draft.is_new && !draft.removed && draft.is_untouched() => {
                self.drafts.remove(at);
            }
            Some(at) => self.drafts[at] = draft,
            None if draft.is_new || draft.removed || !draft.is_untouched() => {
                self.drafts.push(draft);
            }
            None => {}
        }
        cx.notify();
    }

    /// A field's text changed.
    fn edit(&mut self, (id, column): &Place, value: String, cx: &mut Context<Self>) {
        let sheet = self.sheet(cx);
        let Some(mut row) = sheet.rows.into_iter().find(|row| row.id == *id) else {
            return;
        };
        match *column {
            MODEL => row.model = value,
            ALIAS => {
                let saved = alias_cell(&sheet.selected, &row.model);
                if !row.is_new && saved.is_saved(&value) {
                    row.alias = None;
                    // A restored mapping hides the prices, so what was typed there goes too.
                    if !value.is_empty() {
                        row.values = Default::default();
                    }
                } else {
                    row.alias = Some(value);
                }
            }
            column => {
                let field = column - PRICE;
                let saved = price_cell(&sheet.selected, &row.model, field);
                let restored = !row.is_new && saved.is_saved(&value);
                row.values[field] = (!restored).then_some(value);
            }
        }
        self.update(row, cx);
    }

    fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = format!("new:{}", self.next_row);
        self.next_row += 1;
        let draft = Draft {
            id: id.clone(),
            is_new: true,
            ..Default::default()
        };
        self.update(draft, cx);
        let state = self.field((id, MODEL), "", t("Model ID"), window, cx);
        state.update(cx, |state, cx| state.focus(window, cx));
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let sheet = self.sheet(cx);
        let retry = self.attempt.take().filter(Attempt::failed);
        let mut attempt = retry.unwrap_or_else(|| Attempt {
            drafts: sheet.staged.clone(),
            machines: (sheet.selected.iter())
                .map(|target| {
                    let again = Outcome::Failed(String::new());
                    (target.key, target.label.clone(), again)
                })
                .collect(),
        });
        let mut writes: Vec<(ServerKey, Changes)> = Vec::new();
        for (key, _, outcome) in &mut attempt.machines {
            if !matches!(outcome, Outcome::Failed(_)) {
                continue;
            }
            let Some(target) = sheet.all.iter().find(|target| target.key == *key) else {
                *outcome = Outcome::Failed(t("Environment removed").into());
                continue;
            };
            let changes = changes(target, &attempt.drafts);
            let refused = (target.unavailable.map(str::to_owned))
                .or_else(|| changes.errors.first().map(|(_, error)| error.clone()))
                .or_else(|| {
                    (!changes.aliases.is_empty() && target.aliases.is_none())
                        .then(|| t("Update server to map models").into())
                });
            *outcome = match refused {
                Some(error) => Outcome::Failed(error),
                None if changes.prices.is_empty() && changes.aliases.is_empty() => Outcome::Saved,
                None => {
                    writes.push((*key, changes));
                    Outcome::Saving
                }
            };
        }
        self.attempt = Some(attempt);
        for (key, changes) in writes {
            let mut patch = json!({});
            if !changes.prices.is_empty() {
                patch["usagePriceOverrides"] = changes.prices.into();
            }
            if !changes.aliases.is_empty() {
                patch["usageModelAliases"] = changes.aliases.into();
            }
            let view = cx.entity().downgrade();
            self.session.update(cx, |session, cx| {
                session.rpc_on(
                    key,
                    "server.updateSettings",
                    json!({ "patch": patch }),
                    cx,
                    move |_, result, cx| {
                        cx.defer(move |cx| {
                            let _ = view.update(cx, |view, cx| {
                                let outcome = match result {
                                    Ok(_) => Outcome::Saved,
                                    Err(_) => Outcome::Failed(t(FAILED).into()),
                                };
                                if let Some(attempt) = &mut view.attempt {
                                    attempt.set(key, outcome);
                                }
                                view.settle(cx);
                            });
                        });
                    },
                );
            });
        }
        self.settle(cx);
    }

    /// Drops the edits once every machine has them.
    fn settle(&mut self, cx: &mut Context<Self>) {
        if !self.locked() {
            self.drafts.clear();
        }
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if !self.pending() {
            cx.emit(Dismissed);
        }
    }

    /// The input of a cell, holding `value` whatever was in it.
    fn field(
        &mut self,
        place: Place,
        value: &str,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let field = self.fields.entry(place.clone()).or_insert_with(|| {
            let text = Rc::new(RefCell::new(value.to_owned()));
            let before = text.clone();
            let is_price = place.1 >= PRICE;
            let first = value.to_owned();
            let state = cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(first)
                    .validate(move |next, _| !is_price || is_price_edit(&before.borrow(), next))
            });
            let events = cx.subscribe(&state, {
                move |this: &mut Self, state, event: &InputEvent, cx| match event {
                    InputEvent::Change => {
                        let value = state.read(cx).value().to_string();
                        if let Some(field) = this.fields.get(&place) {
                            field.text.replace(value.clone());
                        }
                        this.suggesting = (place.1 < PRICE).then(|| (place.clone(), None));
                        this.edit(&place, value, cx);
                    }
                    InputEvent::Blur => {
                        this.suggesting = None;
                        cx.notify();
                    }
                    _ => {}
                }
            });
            Field {
                state,
                text,
                hint: "",
                _events: events,
            }
        });
        let state = field.state.clone();
        if *field.text.borrow() != value {
            field.text.replace(value.to_owned());
            let value = value.to_owned();
            state.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        if std::mem::replace(&mut field.hint, placeholder) != placeholder {
            state.update(cx, |state, cx| {
                state.set_placeholder(placeholder, window, cx);
            });
        }
        state
    }

    /// The models a field offers, by what is typed in it (`datalist`).
    fn suggestions(&self, (_, column): &Place, typed: &str, sheet: &Sheet) -> Vec<String> {
        let typed = typed.trim().to_lowercase();
        let used = (self.known.iter())
            .filter(|(key, _)| sheet.selected.iter().any(|target| target.key == *key))
            .map(|(_, model)| model);
        let models: BTreeSet<&String> = sheet.custom.iter().chain(used).collect();
        let offered = |model: &str| match *column {
            MODEL => !sheet.custom.contains(model),
            _ => (sheet.selected.iter()).all(|target| {
                (target.aliases.as_ref()).is_none_or(|aliases| aliases.get(model).is_none())
            }),
        };
        (models.into_iter())
            .filter(|model| {
                let low = model.to_lowercase();
                offered(model) && low.contains(&typed) && low != typed
            })
            .cloned()
            .collect()
    }

    fn cell(
        &mut self,
        place: Place,
        value: &str,
        placeholder: &'static str,
        sheet: &Sheet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = theme(cx).clone();
        let locked = self.locked();
        let state = self.field(place.clone(), value, placeholder, window, cx);
        let focused = state.read(cx).focus_handle(cx).is_focused(window);
        let invalid = place.1 == MODEL && matches!(sheet.errors.get(&place.0), Some(Some(_)));
        let mono = place.1 >= PRICE;
        let field = widgets::field(&theme, None)
            .h(dp(30.))
            .w_full()
            .min_w_0()
            .px(px(1.))
            .rounded(dp(6.))
            .when(invalid, |field| {
                field.border_color(theme.destructive.opacity(0.36))
            })
            .when(mono, |field| {
                tabular(field).font_family(crate::prefs::mono_font())
            })
            .when(locked, |field| field.opacity(0.64))
            .child(
                Input::new(&state)
                    .appearance(false)
                    .small()
                    .text_xs()
                    .disabled(locked),
            );
        let field = if focused {
            widgets::focus_ring(field, &theme)
        } else {
            field
        };
        let offers = match &self.suggesting {
            Some((at, on)) if *at == place && focused => Some(*on),
            _ => None,
        };
        let list = offers.and_then(|on| self.offer(&place, value, on, sheet, cx));
        let pressed = place.clone();
        div()
            .relative()
            .w_full()
            .when(place.1 < PRICE && !locked, |cell| {
                cell.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.suggesting = Some((pressed.clone(), None));
                        cx.notify();
                    }),
                )
            })
            .child(field)
            .children(list)
    }

    /// The list under a field, and its keys.
    fn offer(
        &self,
        place: &Place,
        typed: &str,
        on: Option<usize>,
        sheet: &Sheet,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let models = self.suggestions(place, typed, sheet);
        if models.is_empty() {
            return None;
        }
        let theme = theme(cx).clone();
        let rows = models.iter().enumerate().map(|(index, model)| {
            let (place, picked) = (place.clone(), model.clone());
            let (accent, ink) = (theme.accent, theme.foreground);
            div()
                .id(("usage-price-offer", index))
                .px_2()
                .py_1()
                .rounded(dp(4.))
                .text_xs()
                .line_height(dp(16.))
                .cursor_pointer()
                .when(on == Some(index), |row| row.bg(accent).text_color(ink))
                .hover(move |style| style.bg(accent).text_color(ink))
                .child(model.clone())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                        this.take_offer(&place, picked.clone(), cx);
                    }),
                )
        });
        Some(
            deferred(
                div().absolute().top(dp(32.)).left_0().child(
                    crate::ui::popup(&theme)
                        .id("usage-price-offers")
                        .min_w(dp(180.))
                        .max_h(dp(208.))
                        .p_1()
                        .overflow_y_scroll()
                        .children(rows),
                ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }

    fn take_offer(&mut self, place: &Place, model: String, cx: &mut Context<Self>) {
        self.suggesting = None;
        self.edit(place, model, cx);
    }

    /// The arrows, Enter and Escape in the list under a field, ahead of the field itself.
    fn list_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some((place, on)) = self.suggesting.clone() else {
            return;
        };
        let typed = (self.fields.get(&place))
            .map(|field| field.text.borrow().clone())
            .unwrap_or_default();
        let sheet = self.sheet(cx);
        let models = self.suggestions(&place, &typed, &sheet);
        if models.is_empty() {
            return;
        }
        let last = models.len() - 1;
        match (&*event.keystroke.key, on) {
            ("down", at) => {
                let next = at.map_or(0, |at| if at == last { 0 } else { at + 1 });
                self.suggesting = Some((place, Some(next)));
            }
            ("up", at) => {
                let next = at.map_or(last, |at| at.checked_sub(1).unwrap_or(last));
                self.suggesting = Some((place, Some(next)));
            }
            ("enter", Some(at)) => self.take_offer(&place, models[at.min(last)].clone(), cx),
            ("escape", _) => self.suggesting = None,
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// "Apply to" and its list of machines.
    fn apply_to(&self, sheet: &Sheet, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let muted = theme.muted_foreground;
        let locked = self.pending() || sheet.staged.iter().any(|draft| !draft.only_model());
        let label = match &self.picked {
            None => t("All environments").to_owned(),
            Some(_) => destination(&sheet.selected),
        };
        let ring = dialog::focus_ring(theme);
        let open = self.list_open && !locked;
        let trigger = widgets::outline_button("usage-prices-apply", None, label, false, theme)
            .h(dp(28.))
            .px(dp(9.))
            .gap(dp(6.))
            .track_focus(&self.list)
            .focus_visible(move |style| style.shadow(vec![ring]))
            .child(icon("chevron-down", dp(14.), muted).mx(dp(widgets::ICON_INSET)))
            .map(|trigger| {
                if locked {
                    return trigger.opacity(0.64).cursor_default();
                }
                trigger.on_click(cx.listener(move |this, _, _, cx| {
                    this.list_open = !open;
                    cx.notify();
                }))
            });
        let popup = open.then(|| {
            let all = self.picked.is_none();
            let keys: HashSet<ServerKey> = sheet.selected.iter().map(|target| target.key).collect();
            let total = sheet.all.len();
            let rows = sheet.all.iter().enumerate().map(|(index, target)| {
                let content = div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(menu::Name(target.label.clone().into())),
                    )
                    .children(
                        (target.unavailable)
                            .map(|why| div().text_xs().text_color(muted).child(why)),
                    );
                let mut next = keys.clone();
                if !next.remove(&target.key) {
                    next.insert(target.key);
                }
                let id = ("usage-prices-machine", index);
                menu::checkbox(id, keys.contains(&target.key), content, theme)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select((next.len() < total).then(|| next.clone()), cx);
                    }))
                    .into_any_element()
            });
            let rows: Vec<AnyElement> = rows.collect();
            deferred(
                div().absolute().top(dp(32.)).left_0().child(
                    menu::surface(theme)
                        .id("usage-prices-machines")
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.list_open = false;
                            cx.notify();
                        }))
                        .child(
                            menu::checkbox("usage-prices-all", all, t("All environments"), theme)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select(all.then(HashSet::new), cx);
                                })),
                        )
                        .child(menu::separator(theme))
                        .children(rows),
                ),
            )
            .with_priority(1)
        });
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .text_sm()
                            .line_height(dp(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(t("Apply to")),
                    )
                    .child(div().relative().min_w_0().child(trigger).children(popup)),
            )
            .child(
                div()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(muted)
                    .child(t("USD / million tokens")),
            )
    }

    fn table(
        &mut self,
        sheet: &Sheet,
        width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = theme(cx).clone();
        let locked = self.locked();
        let whole = (width - 2.).max(TABLE);
        let (first, second) = (whole * 0.22, whole * 0.18);
        let price = (whole - first - second - 40.) / 4.;
        let widths = [first, second, price, price, price, price, 40.];
        let labels = [t("Model ID"), t("Map to")]
            .into_iter()
            .chain(FIELDS.iter().map(|(_, label, _)| t(label)));
        let add = small_button("usage-price-add", "plus", locked, &theme).when(!locked, |button| {
            button.on_click(cx.listener(|this, _, window, cx| this.add_row(window, cx)))
        });
        let head = div()
            .flex()
            .h(dp(40.))
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .font_weight(FontWeight::MEDIUM)
            .children(
                (labels.zip(widths))
                    .map(|(label, width)| div().flex_none().w(px(width)).px_2().child(label)),
            )
            .child(div().flex_none().w(dp(40.)).px_2().child(add));
        let last = sheet.rows.len().saturating_sub(1);
        let rows: Vec<Div> = (sheet.rows.iter().enumerate())
            .map(|(index, row)| {
                let hover = theme.muted.opacity(0.5);
                self.row(row, sheet, &widths, window, cx)
                    .when(index < last, |line| {
                        line.border_b_1().border_color(theme.border)
                    })
                    .hover(move |style| style.bg(hover))
            })
            .collect();
        let empty = rows.is_empty().then(|| {
            let missing = sheet.selected.iter().any(|target| target.prices.is_none());
            div()
                .flex()
                .justify_center()
                .py_8()
                .text_color(theme.muted_foreground)
                .child(if missing {
                    t("Some environment prices are unavailable.")
                } else {
                    t("No custom prices or mappings. Add a row to set one.")
                })
        });
        div()
            .rounded(crate::theme::radius())
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .id("usage-price-table")
                    .overflow_x_scroll()
                    .text_xs()
                    .line_height(dp(16.))
                    .child(
                        div()
                            .w(px(whole))
                            .child(head)
                            .children(rows)
                            .children(empty),
                    ),
            )
            .into_any_element()
    }

    fn row(
        &mut self,
        row: &Draft,
        sheet: &Sheet,
        widths: &[f32; 7],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = theme(cx).clone();
        let muted = theme.muted_foreground;
        let place = |column: usize| (row.id.clone(), column);
        let cell = |at: usize| div().flex_none().w(px(widths[at])).p_2();
        let error = sheet.errors.get(&row.id).cloned().flatten();
        let model = if row.is_new {
            self.cell(place(MODEL), &row.model, t("Model ID"), sheet, window, cx)
        } else {
            div()
                .when(row.removed, |model| model.text_color(muted).line_through())
                .child(row.model.clone())
        };
        let error = error.map(|error| div().mt_1().text_color(theme.destructive).child(error));
        let mut line = div()
            .flex()
            .items_center()
            .child(cell(0).child(model).children(error));
        let known = alias_cell(&sheet.selected, &row.model);
        let alias = row.alias.clone().unwrap_or(known.value);
        let counted = alias.trim().to_owned();
        let rest: f32 = widths[2..6].iter().sum();
        if row.removed {
            line = line.child(
                div()
                    .flex_none()
                    .w(px(widths[1] + rest))
                    .p_2()
                    .text_color(muted)
                    .child(t("Automatic pricing after saving")),
            );
        } else {
            let hint = if row.is_new {
                t("Optional")
            } else {
                known.placeholder
            };
            line =
                line.child(cell(1).child(self.cell(place(ALIAS), &alias, hint, sheet, window, cx)));
            if counted.is_empty() {
                for (field, (_, _, optional)) in FIELDS.iter().enumerate() {
                    let known = price_cell(&sheet.selected, &row.model, field);
                    let (saved, hint) = match (row.is_new, optional) {
                        (false, _) => (known.value, known.placeholder),
                        (true, true) => (String::new(), t("Input rate")),
                        (true, false) => (String::new(), "0.00"),
                    };
                    let value = row.values[field].clone().unwrap_or(saved);
                    let at = field + PRICE;
                    let input = self.cell(place(at), &value, hint, sheet, window, cx);
                    line = line.child(cell(at).child(input));
                }
            } else {
                line = line.child(
                    div()
                        .flex_none()
                        .w(px(rest))
                        .p_2()
                        .text_color(muted)
                        .child(tr!("Counted as {}", _ = counted)),
                );
            }
        }
        let locked = self.locked();
        let (glyph, tip) = if row.removed {
            ("rotate-ccw", t("Undo reset"))
        } else if row.is_new {
            ("x", t("Remove row"))
        } else {
            ("rotate-ccw", t("Reset to automatic"))
        };
        let id = SharedString::from(format!("usage-price-drop-{}", row.id));
        let edited = row.clone();
        let button = small_button(id, glyph, locked, &theme)
            .tip(tip)
            .when(!locked, |button| {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    let mut row = edited.clone();
                    if row.is_new {
                        this.drafts.retain(|draft| draft.id != row.id);
                        this.fields.retain(|(id, _), _| *id != row.id);
                        cx.notify();
                        return;
                    }
                    row.removed = !row.removed;
                    this.update(row, cx);
                }))
            });
        line.child(cell(6).child(button))
    }

    fn footer(&self, sheet: &Sheet, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let pending = self.pending();
        let failed = !pending && self.attempt.as_ref().is_some_and(Attempt::failed);
        let changed = !sheet.staged.is_empty();
        let note = changed.then(|| {
            tr!(
                "Changes apply to {destination}",
                destination = destination(&sheet.selected)
            )
        });
        let discard = changed.then(|| {
            let label = if failed {
                t("Discard pending changes")
            } else {
                t("Discard changes")
            };
            let button = widgets::ghost_button("usage-prices-discard", None, None, 32., theme)
                .w_auto()
                .px(dp(11.))
                .text_sm()
                .line_height(dp(20.))
                .child(label);
            let button = dialog::focusable(button, &self.stops[0], theme);
            if pending {
                return button.opacity(0.64).cursor_default();
            }
            button.on_click(cx.listener(|this, _, _, cx| {
                this.drafts.clear();
                this.attempt = None;
                cx.notify();
            }))
        });
        let label = if pending {
            t("Saving…")
        } else if failed {
            t("Retry failed saves")
        } else {
            t("Save changes")
        };
        let blocked =
            !failed && (!changed || !sheet.errors.is_empty() || sheet.selected.is_empty());
        let disabled = pending || blocked;
        let mut save = dialog::submit_button(false, label, disabled, &self.stops[1], theme);
        if !disabled {
            save = save.on_click(cx.listener(|this, _, _, cx| this.save(cx)));
        }
        dialog::bare_footer()
            .child(
                div()
                    .flex_1()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .children(note),
            )
            .children(discard)
            .child(save)
    }
}

/// `destinationLabel`.
fn destination(selected: &[Target]) -> String {
    match selected {
        [only] => only.label.clone(),
        several => tr!("{count} environments", count = several.len()),
    }
}

/// `Button size="icon-xs" variant="ghost"`.
fn small_button(
    id: impl Into<gpui_kit::ElementId>,
    glyph: &'static str,
    disabled: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let (hover, ring) = (theme.accent, dialog::focus_ring(theme));
    let button = div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size_6()
        .rounded(crate::theme::radius())
        .child(icon(glyph, dp(14.), theme.foreground.opacity(0.8)));
    if disabled {
        return button.opacity(0.64);
    }
    button
        .cursor_pointer()
        .tab_index(0)
        .hover(move |style| style.bg(hover))
        .focus_visible(move |style| style.shadow(vec![ring]))
}

impl Render for PriceDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let muted = theme.muted_foreground;
        let sheet = self.sheet(cx);
        let width = f32::from(window.viewport_size().width - dp(32.)).min(WIDTH) - 50.;
        let note = |text: String| {
            div()
                .text_xs()
                .line_height(dp(16.))
                .text_color(muted)
                .child(text)
        };
        let table = if sheet.selected.is_empty() {
            let text = if sheet.all.is_empty() {
                t("Connect an environment to set model prices.")
            } else {
                t("Select an environment to see and change its model prices.")
            };
            vec![
                note(text.into())
                    .text_sm()
                    .line_height(dp(20.))
                    .into_any_element(),
            ]
        } else {
            let mut help = t("Blank cache rates use the input price. Enter 0 for free tokens. A mapped model’s usage counts as the model it maps to.").to_owned();
            if sheet.selected.len() > 1 {
                help.push(' ');
                help.push_str(t(
                    "Mixed cells keep each environment’s rate until you edit them.",
                ));
            }
            vec![
                self.table(&sheet, width, window, cx),
                note(help).into_any_element(),
            ]
        };
        let attempt = self.attempt.as_ref().map(|attempt| {
            let lines = attempt.machines.iter().map(|(_, label, outcome)| {
                let (text, ink) = match outcome {
                    Outcome::Failed(error) => {
                        (tr!("Not saved · {error}", error), theme.destructive)
                    }
                    Outcome::Saved => (t("Saved").to_owned(), muted),
                    Outcome::Saving => (t("Saving…").to_owned(), muted),
                };
                div()
                    .flex()
                    .justify_between()
                    .gap_3()
                    .text_xs()
                    .line_height(dp(16.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(muted)
                            .child(label.clone()),
                    )
                    .child(div().text_color(ink).child(text))
            });
            div().flex().flex_col().gap_1().children(lines)
        });
        let body = div()
            .flex()
            .flex_col()
            .gap_4()
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.list_key(event, cx);
            }))
            .child(self.apply_to(&sheet, &theme, cx))
            .children(table)
            .children(attempt);
        let footer = self.footer(&sheet, &theme, cx);
        let view = cx.weak_entity();
        dialog::Frame {
            id: "usage-price-dialog",
            width: WIDTH,
            title: t("Custom model prices").into(),
            description: Some(t("Prices and mappings apply to all past and future usage on the environments you select.").into()),
            bare_footer: true,
            stops: self.tab_order(&sheet, cx),
            ..Default::default()
        }
        .render(body, footer, &theme, move |_, cx| {
            let _ = view.update(cx, |this, cx| {
                if std::mem::take(&mut this.list_open) {
                    cx.notify();
                } else {
                    this.close(cx);
                }
            });
        })
    }
}

impl PriceDialog {
    /// Tab's way through the dialog: the machines, the table's fields, then the footer.
    fn tab_order(&self, sheet: &Sheet, cx: &Context<Self>) -> Vec<FocusHandle> {
        let mut stops = vec![self.list.clone()];
        for row in sheet.rows.iter().filter(|row| !row.removed) {
            let known = alias_cell(&sheet.selected, &row.model).value;
            let mapped = !row.alias.clone().unwrap_or(known).trim().is_empty();
            let first = if row.is_new { MODEL } else { ALIAS };
            let last = if mapped { ALIAS } else { PRICE + 3 };
            stops.extend((first..=last).filter_map(|column| {
                let field = self.fields.get(&(row.id.clone(), column))?;
                Some(field.state.read(cx).focus_handle(cx))
            }));
        }
        if !sheet.staged.is_empty() {
            stops.push(self.stops[0].clone());
            stops.push(self.stops[1].clone());
        }
        stops
    }
}
