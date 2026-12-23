//! "Load balancing" under the environments (`LoadBalancingSettings.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div,
};
use serde_json::{Map, Value, json};
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::{ConnectionStatus, FailureReason};

use super::{Choice, SelectSize, environments};
use crate::i18n::{meaning, t};
use crate::prefs::dp;
use crate::session::balance;
use crate::settings::widgets::{self, fade};
use crate::settings::{SettingsView, jump, store, title};
use crate::theme::Theme;
use crate::ui::icon;

const FOLD: &str = "load-balancing";

/// `loadPreferenceForWeight`.
fn preference(weight: i64) -> i64 {
    match weight {
        balance::NORMAL => balance::NORMAL,
        0 => 0,
        less if less < balance::NORMAL => 25,
        _ => 100,
    }
}

fn options() -> Vec<Choice> {
    vec![
        Choice::new(100, t("Prefer")),
        Choice::new(balance::NORMAL, meaning(0xca27_2a64_9715_dd4d, "Normal")),
        Choice::new(25, t("Less often")),
        Choice::new(0, t("Manual only")),
    ]
}

struct Listed {
    key: ServerKey,
    id: String,
    name: String,
    weight: i64,
}

/// `summarizeLoadPreferences`: the machines that are not at their normal weight.
fn summary(machines: &[Listed]) -> String {
    let parts: Vec<String> = (machines.iter())
        .filter_map(|machine| {
            let environment = &machine.name;
            match machine.weight {
                100 => Some(tr!("{environment} prefer", environment)),
                25 => Some(tr!("{environment} less often", environment)),
                0 => Some(tr!("{environment} manual only", environment)),
                _ => None,
            }
        })
        .collect();
    parts.join(" · ")
}

pub fn section(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let host = view.host.read(cx);
    let primary = host.primary().key;
    let mut machines: Vec<_> = (host.machines.iter())
        .filter(|machine| {
            let unsupported = matches!(&machine.status, ConnectionStatus::Blocked(error)
                if error.reason == FailureReason::Unsupported);
            machine.saved.enabled && !unsupported
        })
        .filter_map(|machine| {
            let id = machine.environment_id()?.to_owned();
            let weight = preference(balance::weight(&id, cx));
            let listed = Listed {
                key: machine.key,
                id,
                name: machine.saved.label.clone(),
                weight,
            };
            Some(((!machine.saved.pinned, machine.key != primary), listed))
        })
        .collect();
    machines.sort_by_key(|(order, _)| *order);
    let machines: Vec<Listed> = machines.into_iter().map(|(_, listed)| listed).collect();
    if machines.len() < 2 {
        return None;
    }
    let on = balance::enabled(cx);
    let name = title(FOLD);
    if jump::is_aimed_at(&name) {
        view.unfolded.insert(FOLD.into());
    }
    let open = view.unfolded.contains(FOLD);
    let summary = if on {
        summary(&machines)
    } else {
        meaning(0xcba3_2673_d613_be50, "Off").to_owned()
    };
    let ring = crate::ui::outline(theme);
    let fold = div()
        .id("load-balancing-fold")
        .tab_index(0)
        .focus_visible(move |style| style.shadow(vec![ring]))
        .flex()
        .flex_1()
        .min_w_0()
        .min_h(dp(44.))
        .items_center()
        .gap_2()
        .py_2()
        .rounded(dp(6.))
        .cursor_pointer()
        .on_click(cx.listener(|this, _, _, cx| {
            if !this.unfolded.remove(FOLD) {
                this.unfolded.insert(FOLD.into());
            }
            cx.notify();
        }))
        .child(icon(
            if open {
                "chevron-down"
            } else {
                "chevron-right"
            },
            dp(16.),
            theme.muted_foreground,
        ))
        .child(
            div()
                .flex_none()
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(name.clone()),
        )
        .when(!summary.is_empty(), |line| {
            line.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(summary),
            )
        });
    let switch = widgets::switch("load-balancing-switch", on, false, theme).on_click(cx.listener(
        move |_, _, _, cx| {
            store::set_client(vec![("loadBalancingEnabled".into(), json!(!on))], cx);
            cx.notify();
        },
    ));
    let header = div()
        .relative()
        .children(jump::mark(&name, theme))
        .flex()
        .items_center()
        .gap_4()
        .px_4()
        .child(fold)
        .child(div().flex_none().py(dp(6.)).child(switch));
    let content = open.then(|| {
        let mut rows = vec![
            div()
                .px_4()
                .py(dp(10.))
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(t("New threads in shared projects start on the machine with the most free CPU and memory, weighted by each machine's preference."))
                .into_any_element(),
        ];
        rows.extend(machines.iter().map(|machine| row(view, machine, on, theme, cx)));
        div()
            .border_t_1()
            .border_color(fade(theme.border, 0.5))
            .children(rows.into_iter().enumerate().map(|(index, row)| {
                div()
                    .when(index > 0, |row| {
                        row.border_t_1().border_color(fade(theme.border, 0.5))
                    })
                    .child(row)
            }))
    });
    let whole = div().child(header).children(content).into_any_element();
    Some(widgets::group(vec![whole], theme).into_any_element())
}

fn row(
    view: &SettingsView,
    listed: &Listed,
    on: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let id = format!("load-preference-{}", listed.key);
    let environment = listed.id.clone();
    let select = view.select_as(
        id.as_str(),
        &Value::from(listed.weight),
        options(),
        128.,
        SelectSize::Tiny,
        theme,
        cx,
        move |_, value, cx| {
            let weights = store::client_value("loadBalancingWeights", cx);
            let mut weights: Map<String, Value> = weights.as_object().cloned().unwrap_or_default();
            weights.insert(environment.clone(), value);
            store::set_client(vec![("loadBalancingWeights".into(), weights.into())], cx);
        },
    );
    let host = view.host.read(cx);
    let machine = host.machine(listed.key);
    let place = if listed.key == host.primary().key {
        t("This machine").to_owned()
    } else {
        environments::transport(machine)
    };
    div()
        .flex()
        .items_center()
        .gap_3()
        .px_4()
        .py(dp(10.))
        .child(icon(machine.icon(), dp(16.), theme.muted_foreground))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(listed.name.clone()),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(place),
                ),
        )
        .child(widgets::usable(id, select, on))
        .into_any_element()
}
