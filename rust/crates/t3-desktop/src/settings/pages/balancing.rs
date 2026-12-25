//! "Load balancing" and "Pull request sharing" under the environments
//! (`LoadBalancingSettings.tsx`, `PullRequestRoutingSettings.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};
use serde_json::{Map, Value, json};
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::{ConnectionStatus, FailureReason};

use super::{Choice, SelectSize, environments};
use crate::environments::Sharing;
use crate::i18n::{meaning, t};
use crate::prefs::dp;
use crate::session::balance;
use crate::settings::widgets::{self, fade};
use crate::settings::{SettingsView, jump, store, title};
use crate::theme::Theme;
use crate::ui::icon;

const FOLD: &str = "load-balancing";
const SHARING: &str = "pull-request-routing";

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
    sharing: Sharing,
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

/// `loadBalancingEnvironments`: the switched-on machines, pinned ones and this one first.
fn machines(view: &SettingsView, cx: &Context<SettingsView>) -> Vec<Listed> {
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
                sharing: machine.saved.sharing(),
            };
            Some(((!machine.saved.pinned, machine.key != primary), listed))
        })
        .collect();
    machines.sort_by_key(|(order, _)| *order);
    machines.into_iter().map(|(_, listed)| listed).collect()
}

pub fn sections(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let machines = machines(view, cx);
    if machines.len() < 2 {
        return Vec::new();
    }
    vec![
        balancing(view, &machines, theme, cx),
        sharing(view, &machines, theme, cx),
    ]
}

fn balancing(
    view: &mut SettingsView,
    machines: &[Listed],
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let on = balance::enabled(cx);
    let summary = if on {
        summary(machines)
    } else {
        meaning(0xcba3_2673_d613_be50, "Off").to_owned()
    };
    let switch = widgets::switch("load-balancing-switch", on, false, theme).on_click(cx.listener(
        move |_, _, _, cx| {
            store::set_client(vec![("loadBalancingEnabled".into(), json!(!on))], cx);
            cx.notify();
        },
    ));
    let about = t(
        "New threads in shared projects start on the machine with the most free CPU and memory, weighted by each machine's preference.",
    );
    let rows = |view: &SettingsView, cx: &mut Context<SettingsView>| {
        let select = |machine: &Listed, cx: &mut Context<SettingsView>| {
            let id = format!("load-preference-{}", machine.key);
            let environment = machine.id.clone();
            let select = view.select_as(
                id.as_str(),
                &Value::from(machine.weight),
                options(),
                144.,
                SelectSize::Tiny,
                theme,
                cx,
                move |_, value, cx| {
                    let weights = store::client_value("loadBalancingWeights", cx);
                    let mut weights: Map<String, Value> =
                        weights.as_object().cloned().unwrap_or_default();
                    weights.insert(environment.clone(), value);
                    store::set_client(vec![("loadBalancingWeights".into(), weights.into())], cx);
                },
            );
            widgets::usable(id, select, on).into_any_element()
        };
        (machines.iter())
            .map(|machine| {
                let select = select(machine, cx);
                row(view, machine, select, theme, cx)
            })
            .collect()
    };
    let switch = Some(switch.into_any_element());
    fold(view, FOLD, summary, switch, about, rows, theme, cx)
}

/// `summarizePullRequestRouting`
fn sharing_summary(machines: &[Listed]) -> String {
    let labels = |sharing: Sharing| {
        let labels: Vec<&str> = (machines.iter())
            .filter(|machine| machine.sharing == sharing)
            .map(|machine| machine.name.as_str())
            .collect();
        (!labels.is_empty()).then(|| labels.join(", "))
    };
    let mut groups = Vec::new();
    if let Some(machines) = labels(Sharing::ReadWrite) {
        groups.push(tr!("{machines} read and act", machines));
    }
    if let Some(machines) = labels(Sharing::Read) {
        groups.push(tr!("{machines} read PRs", machines));
    }
    if groups.is_empty() {
        return meaning(0xb745_d481_a18e_6108, "Off").to_owned();
    }
    groups.join(" · ")
}

fn sharing(
    view: &mut SettingsView,
    machines: &[Listed],
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let choices = || {
        vec![
            Choice::new(json!(Sharing::Off), meaning(0xb745_d481_a18e_6108, "Off")),
            Choice::new(json!(Sharing::Read), t("Read PRs")),
            Choice::new(json!(Sharing::ReadWrite), t("Read and act")),
        ]
    };
    let about = t(
        "Machines you trust here can read PR data through each other's source control access. Enable both machines. Read and act may use broader permissions than the machine that owns them. This applies only to this device.",
    );
    let rows = |view: &SettingsView, cx: &mut Context<SettingsView>| {
        (machines.iter())
            .map(|machine| {
                let key = machine.key;
                let select = view.select_as(
                    &format!("pull-request-sharing-{key}"),
                    &json!(machine.sharing),
                    choices(),
                    144.,
                    SelectSize::Tiny,
                    theme,
                    cx,
                    move |view, value, cx| {
                        let Ok(sharing) = serde_json::from_value::<Sharing>(value) else {
                            return;
                        };
                        view.host.clone().update(cx, |host, cx| {
                            host.edit_machine(key, cx, |saved| saved.share_pulls(sharing));
                        });
                    },
                );
                row(view, machine, select, theme, cx)
            })
            .collect()
    };
    let summary = sharing_summary(machines);
    fold(view, SHARING, summary, None, about, rows, theme, cx)
}

/// `FoldedSettingsSection`
#[expect(clippy::too_many_arguments, reason = "the parts of one section")]
fn fold(
    view: &mut SettingsView,
    id: &'static str,
    summary: String,
    control: Option<AnyElement>,
    about: &'static str,
    rows: impl FnOnce(&SettingsView, &mut Context<SettingsView>) -> Vec<AnyElement>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let name = title(id);
    if jump::is_aimed_at(&name) {
        view.unfolded.insert(id.into());
    }
    let open = view.unfolded.contains(id);
    let ring = crate::ui::outline(theme);
    let fold = div()
        .id(SharedString::from(format!("{id}-fold")))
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
        .on_click(cx.listener(move |this, _, _, cx| {
            if !this.unfolded.remove(id) {
                this.unfolded.insert(id.into());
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
    let header = div()
        .relative()
        .children(jump::mark(&name, theme))
        .flex()
        .items_center()
        .gap_4()
        .px_4()
        .child(fold)
        .children(control.map(|control| div().flex_none().py(dp(6.)).child(control)));
    let content = open.then(|| {
        let mut content = vec![
            div()
                .px_4()
                .py(dp(10.))
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(about)
                .into_any_element(),
        ];
        content.extend(rows(view, cx));
        div()
            .border_t_1()
            .border_color(fade(theme.border, 0.5))
            .children(content.into_iter().enumerate().map(|(index, row)| {
                div()
                    .when(index > 0, |row| {
                        row.border_t_1().border_color(fade(theme.border, 0.5))
                    })
                    .child(row)
            }))
    });
    let whole = div().child(header).children(content).into_any_element();
    widgets::group(vec![whole], theme).into_any_element()
}

fn row(
    view: &SettingsView,
    listed: &Listed,
    select: AnyElement,
    theme: &Theme,
    cx: &Context<SettingsView>,
) -> AnyElement {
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
        .child(select)
        .into_any_element()
}
