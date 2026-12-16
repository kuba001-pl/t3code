//! `DiagnosticsSettingsPanel`'s resource monitor and collection health, from the first
//! `subscribeResourceTelemetry` snapshot.

use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, IntoElement, ParentElement, StatefulInteractiveElement,
    Styled, Window, div, px, rgb,
};
use serde_json::{Value, json};

use crate::settings::widgets;
use crate::settings::{Load, SettingsView};
use crate::theme::Theme;

fn bytes(value: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = value.max(0.);
    let mut unit = 0;
    while value >= 1024. && unit < UNITS.len() - 1 {
        value /= 1024.;
        unit += 1;
    }
    if unit == 0 {
        format!("{} B", value.round() as i64)
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn duration_ms(ms: f64) -> String {
    let seconds = (ms / 1000.).round() as i64;
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {}s", seconds / 60, seconds % 60)
    }
}

fn pill(text: &str, tone: Hsla) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .h(px(24.))
        .px_3()
        .rounded_full()
        .border_1()
        .border_color(tone.opacity(0.302))
        .bg(tone.opacity(0.102))
        .text_size(px(10.))
        .line_height(px(14.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tone)
        .child(text.to_owned())
}

fn tile(label: &str, value: String, detail: String, theme: &Theme) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .gap_1()
        .p_5()
        .child(
            div()
                .text_size(px(10.))
                .line_height(px(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(widgets::fade(theme.muted_foreground, 0.702))
                .child(label.to_uppercase()),
        )
        .child(
            div()
                .mt_2()
                .text_size(px(24.))
                .line_height(px(32.))
                .font_weight(FontWeight::SEMIBOLD)
                .font_family(crate::assets::MONO_FONT)
                .text_color(theme.foreground)
                .child(value),
        )
        .child(
            div()
                .text_size(px(10.))
                .line_height(px(14.))
                .text_color(widgets::fade(theme.muted_foreground, 0.6))
                .child(detail),
        )
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let snapshot = match view.loaded("telemetry") {
        Some(Load::Ready(value)) => value
            .get("snapshot")
            .cloned()
            .unwrap_or_else(|| value.clone()),
        _ => Value::Null,
    };
    let failed = matches!(view.loaded("telemetry"), Some(Load::Failed(_)));
    let groups = &snapshot["groups"];
    let sum = |key: &str| -> f64 {
        ["backend", "electron", "monitor"]
            .iter()
            .map(|group| groups[group][key].as_f64().unwrap_or(0.))
            .sum()
    };
    let native = snapshot["health"]["native"]["status"]
        .as_str()
        .unwrap_or("unavailable");
    let red: Hsla = rgb(0xfb_41_4a).into();
    let green: Hsla = rgb(0x00_bc_7d).into();
    let badge = if native == "running" || native == "ready" {
        pill("● NATIVE RUNNING", green).into_any_element()
    } else {
        pill("● NATIVE UNAVAILABLE", red).into_any_element()
    };
    let refresh = widgets::ghost_button("telemetry-refresh", Some("refresh-cw"), None, 20., theme)
        .on_click(cx.listener(|this, _, _, cx| {
            this.data.remove("telemetry");
            this.load_stream("telemetry", "subscribeResourceTelemetry", json!({}), cx);
        }));
    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .px_4()
        .child(
            div()
                .text_base()
                .line_height(px(24.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .flex()
                .items_center()
                .gap_2()
                .child(crate::ui::icon("activity", px(16.), theme.foreground))
                .child("Resource monitor"),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(badge)
                .child(refresh),
        );
    let rows = |tiles: Vec<AnyElement>| div().flex().children(tiles);
    let card = widgets::group(
        vec![
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_5()
                .child(
                    div()
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(widgets::fade(theme.muted_foreground, 0.702))
                        .child("T3 SYSTEM FOOTPRINT"),
                )
                .child(
                    div()
                        .text_xs()
                        .line_height(px(19.5))
                        .text_color(theme.muted_foreground)
                        .child("Live native counters for the server, providers, terminals, desktop processes, and the monitor itself."),
                )
                .into_any_element(),
            rows(vec![
                tile(
                    "Current CPU",
                    format!("{:.1}%", sum("currentCpuPercent")),
                    format!("{} observed CPU time", duration_ms(sum("cpuTimeMs"))),
                    theme,
                )
                .into_any_element(),
                tile(
                    "Resident memory",
                    bytes(sum("currentRssBytes")),
                    format!("{} combined process peaks", bytes(sum("peakRssBytes"))),
                    theme,
                )
                .into_any_element(),
                tile(
                    "Process count",
                    format!("{}", sum("processCount") as i64),
                    format!(
                        "{} starts · {} exits",
                        sum("processStarts") as i64,
                        sum("processExits") as i64
                    ),
                    theme,
                )
                .into_any_element(),
            ])
            .into_any_element(),
            rows(vec![
                tile(
                    "Read throughput",
                    format!("{}/s", bytes(sum("ioReadBytesPerSecond"))),
                    format!("{} observed", bytes(sum("ioReadBytes"))),
                    theme,
                )
                .into_any_element(),
                tile(
                    "Write throughput",
                    format!("{}/s", bytes(sum("ioWriteBytesPerSecond"))),
                    format!("{} observed", bytes(sum("ioWriteBytes"))),
                    theme,
                )
                .into_any_element(),
                tile(
                    "CPU speed limit",
                    snapshot["speedLimitPercent"]["value"]
                        .as_f64()
                        .map_or_else(|| "Unknown".to_owned(), |limit| format!("{limit:.0}%")),
                    format!(
                        "{} thermal state",
                        snapshot["power"]["thermalState"].as_str().unwrap_or("unknown")
                    ),
                    theme,
                )
                .into_any_element(),
            ])
            .into_any_element(),
            div()
                .flex()
                .children(
                    [("backend", "BACKEND + AGENTS", 0x34_d3_99u32), ("electron", "DESKTOP", 0x60_a5_fa), ("monitor", "MONITOR OVERHEAD", 0xf5_9e_0b)]
                        .into_iter()
                        .map(|(key, label, accent)| {
                            let group = &groups[key];
                            let number = |field: &str| group[field].as_f64().unwrap_or(0.);
                            let cell = |name: &str, value: String| {
                                div()
                                    .flex()
                                    .flex_col()
                                    .w(px(108.))
                                    .child(
                                        div()
                                            .text_size(px(10.))
                                            .line_height(px(14.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(widgets::fade(theme.muted_foreground, 0.451))
                                            .child(name.to_owned()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .line_height(px(16.))
                                            .font_family(crate::assets::MONO_FONT)
                                            .text_color(theme.foreground.opacity(0.902))
                                            .child(value),
                                    )
                            };
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .gap_3()
                                .p_5()
                                .border_t_2()
                                .border_color(Hsla::from(rgb(accent)).opacity(0.6))
                                .child(
                                    div()
                                        .flex()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(px(10.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(widgets::fade(theme.muted_foreground, 0.749))
                                                .child(label),
                                        )
                                        .child(
                                            div()
                                                .px_2()
                                                .rounded(px(6.))
                                                .bg(theme.foreground.opacity(0.016))
                                                .text_size(px(10.))
                                                .font_family(crate::assets::MONO_FONT)
                                                .text_color(widgets::fade(theme.muted_foreground, 0.702))
                                                .child(format!("{} processes", number("processCount") as i64)),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .gap_4()
                                        .child(cell("CPU", format!("{:.1}%", number("currentCpuPercent"))))
                                        .child(cell("MEMORY", bytes(number("currentRssBytes")))),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .gap_4()
                                        .child(cell("READ", format!("{}/s", bytes(number("ioReadBytesPerSecond")))))
                                        .child(cell("WRITE", format!("{}/s", bytes(number("ioWriteBytesPerSecond"))))),
                                )
                        }),
                )
                .into_any_element(),
        ],
        theme,
    );
    let health = &snapshot["health"];
    let native_error = health["native"]["lastError"]["value"]
        .as_str()
        .or(health["native"]["lastError"].as_str())
        .unwrap_or_default()
        .to_owned();
    let collection_row = |title: &str, detail: String, status: AnyElement| {
        div()
            .flex()
            .items_start()
            .justify_between()
            .gap_4()
            .px_4()
            .py_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(title.to_owned()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(17.875))
                            .text_color(widgets::fade(theme.muted_foreground, 0.651))
                            .child(detail),
                    ),
            )
            .child(status)
            .into_any_element()
    };
    let collection = widgets::group(
        vec![
            collection_row(
                "Desktop host signals not connected",
                "Power, idle, lock, and thermal state are supplied by the desktop host.".into(),
                div().into_any_element(),
            ),
            collection_row(
                "Native process monitor",
                native_error,
                pill(native, if native == "running" { green } else { red }).into_any_element(),
            ),
            collection_row(
                "Electron main process",
                "Available when this page runs inside the desktop app.".into(),
                pill("Desktop only", theme.muted_foreground).into_any_element(),
            ),
        ],
        theme,
    );
    let retry = widgets::outline_button("telemetry-retry", None, "Retry monitor", true, theme)
        .on_click(cx.listener(|this, _, _, cx| {
            this.session.update(cx, |session, cx| {
                session.rpc("server.retryResourceTelemetry", json!({}), cx, |_, _, _| {});
            });
        }))
        .into_any_element();
    let mut out = vec![
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(header)
            .child(card)
            .into_any_element(),
        widgets::section(
            "host-collection",
            "icon:gauge|Host & collection",
            Some(retry),
            None,
            collection,
            theme,
        )
        .into_any_element(),
    ];
    if failed {
        out.insert(
            0,
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("The environment request failed.")
                .into_any_element(),
        );
    }
    out
}
