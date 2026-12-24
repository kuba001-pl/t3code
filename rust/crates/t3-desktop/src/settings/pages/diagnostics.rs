//! `DiagnosticsSettingsPanel`: `ResourceTelemetryDiagnostics` (resource monitor, host and
//! collection health, resource timeline, live process tree, instrumented I/O) from the first
//! `subscribeResourceTelemetry` snapshot, then live processes, resource history, trace
//! diagnostics and OpenTelemetry export. Times are read once per render; nothing repaints
//! on its own.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, linear_color_stop,
    linear_gradient, px, relative, rgb,
};
use serde_json::{Value, json};

use crate::i18n::t;
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::settings::widgets;
use crate::settings::{Load, SettingsView};
use crate::theme::Theme;
use crate::ui::icon;

/// `HISTORY_WINDOWS` (resource timeline) and `RESOURCE_HISTORY_WINDOWS` (resource history):
/// window and bucket, in ms.
const TIMELINE_WINDOWS: [(i64, i64); 4] = [
    (5 * 60_000, 15_000),
    (15 * 60_000, 30_000),
    (30 * 60_000, 60_000),
    (60 * 60_000, 120_000),
];
const HISTORY_WINDOWS: [(i64, i64); 4] = [
    (5 * 60_000, 30_000),
    (15 * 60_000, 60_000),
    (30 * 60_000, 120_000),
    (60 * 60_000, 300_000),
];
const DEFAULT_WINDOW: i64 = 15 * 60_000;

// Tailwind's emerald-500, blue-500 and violet-500 (`bg-success`, `bg-info`, `bg-violet-500`).
const SUCCESS: u32 = 0x00_bc_7d;
const INFO: u32 = 0x2b_7f_ff;
const VIOLET: u32 = 0x8e_51_ff;

/// Loads every read the page shows; `opened` calls this once per visit.
pub fn load(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    view.load_stream("telemetry", "subscribeResourceTelemetry", json!({}), cx);
    let (window, bucket) = window_of(view, "diag-timeline-window", &TIMELINE_WINDOWS);
    view.load(
        "telemetry-history",
        "server.getResourceTelemetryHistory",
        json!({ "windowMs": window, "bucketMs": bucket }),
        cx,
    );
    view.load(
        "process-diagnostics",
        "server.getProcessDiagnostics",
        json!({}),
        cx,
    );
    let (window, bucket) = window_of(view, "diag-history-window", &HISTORY_WINDOWS);
    view.load(
        "process-history",
        "server.getProcessResourceHistory",
        json!({ "windowMs": window, "bucketMs": bucket }),
        cx,
    );
    view.load(
        "trace-diagnostics",
        "server.getTraceDiagnostics",
        json!({}),
        cx,
    );
}

fn window_of(view: &SettingsView, key: &str, windows: &[(i64, i64); 4]) -> (i64, i64) {
    let selected = view
        .scratch
        .get(key)
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_WINDOW);
    windows
        .iter()
        .copied()
        .find(|(window, _)| *window == selected)
        .unwrap_or(windows[1])
}

fn reload(view: &mut SettingsView, key: &str, cx: &mut Context<SettingsView>) {
    view.data.remove(key);
    load(view, cx);
    cx.notify();
}

// ---- formatting (`formatBytes`, `ResourceTelemetryDiagnostics.logic`, `DiagnosticsSettings.logic`)

fn fixed(value: f64, digits: usize) -> String {
    format!("{value:.digits$}")
}

pub fn bytes(value: f64) -> String {
    if value.round() < 1024. {
        return format!("{} B", value.round().max(0.) as i64);
    }
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let scaled = |value: f64| {
        let two = (value * 100.).round() / 100.;
        if two < 10. {
            return (two, 2);
        }
        let one = (value * 10.).round() / 10.;
        if one < 100. {
            (one, 1)
        } else {
            (value.round(), 0)
        }
    };
    let mut next = value / 1024.;
    let mut unit = 0;
    let mut rounded = scaled(next);
    while rounded.0 >= 1024. && unit < UNITS.len() - 1 {
        next /= 1024.;
        unit += 1;
        rounded = scaled(next);
    }
    format!("{} {}", fixed(rounded.0, rounded.1), UNITS[unit])
}

fn rate(value: f64) -> String {
    format!("{}/s", bytes(value))
}

fn cpu_percent(value: f64) -> String {
    fixed(value, 1)
}

fn short_number(value: f64, digits: usize) -> String {
    if value.fract() == 0. {
        fixed(value, 0)
    } else {
        fixed(value, digits)
    }
}

fn round_to(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (value * scale).round() / scale
}

fn cpu_time(seconds: f64) -> String {
    let digits = if seconds >= 10. { 1 } else { 2 };
    let short = round_to(seconds, digits);
    if short < 60. {
        let value = short_number(short, digits as usize);
        return meant!(0x5316_e9d9_a5da_0eb9, "{value}s", value);
    }
    let minutes = seconds / 60.;
    let digits = if minutes >= 10. { 1 } else { 2 };
    let short = round_to(minutes, digits);
    if short < 60. {
        let value = short_number(short, digits as usize);
        return meant!(0x0c53_d0b5_7b21_7d4b, "{value}m", value);
    }
    let value = short_number(round_to(seconds / 3600., 2), 2);
    meant!(0x23fe_7d8d_ce85_d3f8, "{value}h", value)
}

fn duration_seconds(value: f64) -> String {
    short_number(round_to(value, 2), 2)
}

fn duration_micros(value: f64) -> String {
    if value < 1_000. {
        format!("{} µs", value.round() as i64)
    } else if value < 1_000_000. {
        format!("{} ms", duration_seconds(value / 1_000.))
    } else {
        format!("{} s", duration_seconds(value / 1_000_000.))
    }
}

fn diagnostics_duration(value: f64) -> String {
    let ms = value.round();
    if ms < 1_000. {
        return format!("{} ms", ms as i64);
    }
    let digits = if value >= 10_000. { 1 } else { 2 };
    format!(
        "{} s",
        short_number(round_to(value / 1_000., digits), digits as usize)
    )
}

fn window_label(window: i64) -> String {
    let minutes = (window as f64 / 60_000.).round() as i64;
    if minutes < 60 {
        meant!(0x2c50_aed5_9a4f_08c7, "{value}m", value = minutes)
    } else {
        let hours = (minutes as f64 / 60.).round();
        meant!(0x7fd6_e543_b3d4_75d1, "{value}h", value = hours)
    }
}

fn sampling_status(interval: f64) -> String {
    if interval <= 0. {
        t("Sampling on demand").into()
    } else if interval < 1_000. {
        tr!("Sampling every {ms} ms", ms = interval.round() as i64)
    } else {
        let seconds = interval / 1_000.;
        let text = short_number(round_to(seconds, 1), 1);
        tr!(
            "Sampling every {seconds} seconds",
            count = seconds,
            seconds = text
        )
    }
}

/// `formatProcessName`: the command's executable basename.
fn process_name(command: &str) -> String {
    let first = command.split_whitespace().next().unwrap_or(command);
    let first = first.trim_matches(|c| c == '"' || c == '\'');
    first
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(first)
        .to_owned()
}

/// `formatShortProcessName`.
fn short_process_name(command: &str) -> String {
    let name = process_name(command);
    if name.chars().count() <= 42 {
        name
    } else {
        format!("{}...", name.chars().take(39).collect::<String>())
    }
}

/// `Option` on the wire: `{_tag: "Some", value}` or `{_tag: "None"}`.
fn some(value: &Value) -> Option<&Value> {
    match value.get("_tag").and_then(Value::as_str) {
        Some("Some") => value.get("value"),
        Some(_) => None,
        None => (!value.is_null()).then_some(value),
    }
}

fn number(value: &Value, key: &str) -> f64 {
    value[key].as_f64().unwrap_or(0.)
}

fn read_at(load: Option<&Load>) -> Option<String> {
    match load {
        Some(Load::Ready(value)) => value["readAt"].as_str().map(str::to_owned),
        _ => None,
    }
}

// ---- primitives

/// `tracking-*`, in ems.
pub fn tracked(text: &str, ems: f32) -> Div {
    div()
        .flex_none()
        .whitespace_nowrap()
        .font_features(crate::prefs::font_features(&[
            crate::prefs::letter_spacing(ems),
        ]))
        .child(text.to_owned())
}

/// `text-3xs`/`text-2xs font-semibold uppercase tracking-widest`.
fn eyebrow(text: &str, size: f32, color: Hsla) -> Div {
    div()
        .text_size(px(size))
        .line_height(dp(if size <= 10. { 14. } else { 16. }))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color)
        .child(tracked(&text.to_uppercase(), 0.1))
}

fn muted(theme: &Theme, alpha: f32) -> Hsla {
    widgets::fade(theme.muted_foreground, alpha)
}

fn hairline(theme: &Theme, alpha: f32) -> Hsla {
    widgets::fade(theme.border, alpha)
}

fn dot(color: Hsla, size: f32) -> Div {
    div().flex_none().size(px(size)).rounded_full().bg(color)
}

/// `SettingsSection` with a muted icon and a header action.
fn section(
    id: &'static str,
    icon_name: Option<&'static str>,
    title: &str,
    action: Option<AnyElement>,
    body: AnyElement,
    theme: &Theme,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .flex_col()
        .gap(dp(10.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .min_h(dp(28.))
                .px_4()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_base()
                        .line_height(dp(24.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .children(icon_name.map(|name| icon(name, dp(16.), theme.muted_foreground)))
                        .child(title.to_owned()),
                )
                .children(action),
        )
        .child(widgets::group(vec![body], theme).overflow_hidden())
        .into_any_element()
}

/// `RefreshIcon` in a `size="icon-micro"`/`"icon-xs"` ghost button.
fn refresh_button(
    id: &'static str,
    size: f32,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
    on_click: impl Fn(&mut SettingsView, &mut Context<SettingsView>) + 'static,
) -> AnyElement {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded(dp(6.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(icon(
            "refresh-cw",
            dp(if size <= 20. { 12. } else { 14. }),
            theme.muted_foreground,
        ))
        .on_click(cx.listener(move |this, _, _, cx| on_click(this, cx)))
        .into_any_element()
}

/// `LastSampleLabel` / `DiagnosticsLastChecked`.
fn last_checked(at: Option<String>, theme: &Theme) -> AnyElement {
    let text = match at {
        Some(at) => tr!(
            "Checked {time}",
            time = crate::time::relative_ago(&at, crate::time::now())
        ),
        None => t("Checking").to_owned(),
    };
    sample_label(text, theme)
}

fn sample_label(text: String, theme: &Theme) -> AnyElement {
    div()
        .text_size(dp(11.))
        .line_height(dp(16.))
        .text_color(muted(theme, 0.6))
        .child(text)
        .into_any_element()
}

/// `ToggleGroup variant="segmented"` over the history windows.
fn window_selector(
    id: &'static str,
    key: &'static str,
    data_key: &'static str,
    windows: &[(i64, i64); 4],
    view: &SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let (selected, _) = window_of(view, key, windows);
    let dark = theme.is_dark();
    let pressed = if dark {
        widgets::fade(theme.input, 0.72)
    } else {
        theme.background
    };
    div()
        .flex()
        .gap(dp(2.))
        .p(dp(2.))
        .rounded(dp(8.))
        .bg(widgets::fade(theme.input, 0.4))
        .children(windows.iter().map(|&(window, _)| {
            let active = window == selected;
            div()
                .id(SharedString::from(format!("{id}-{window}")))
                .flex()
                .items_center()
                .h(dp(24.))
                .px(dp(11.))
                .rounded(dp(6.))
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .when(active, |toggle| {
                    toggle
                        .bg(pressed)
                        .text_color(theme.foreground)
                        .when(!dark, |toggle| toggle.shadow(widgets::shadow_xs(theme)))
                })
                .when(!active, |toggle| toggle.text_color(theme.muted_foreground))
                .child(window_label(window))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.scratch.insert(key.to_owned(), json!(window));
                    reload(this, data_key, cx);
                }))
        }))
        .into_any_element()
}

/// `StatBlock` in a `StatsGrid` of four.
fn stats_grid(cells: Vec<(&str, String, bool, Option<Hsla>)>, theme: &Theme) -> AnyElement {
    let count = cells.len();
    div()
        .flex()
        .children(
            cells
                .into_iter()
                .enumerate()
                .map(|(index, (label, value, info, tone))| {
                    div()
                        .w(relative(1. / count as f32))
                        .min_w_0()
                        .px_5()
                        .py_3()
                        .when(index > 0, |cell| {
                            cell.border_l_1().border_color(hairline(theme, 0.6))
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(dp(6.))
                                .text_size(dp(11.))
                                .line_height(dp(16.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(muted(theme, 0.7))
                                .child(tracked(&label.to_uppercase(), 0.1))
                                .when(info, |row| {
                                    row.child(
                                        div()
                                            .flex()
                                            .size(dp(14.))
                                            .items_center()
                                            .justify_center()
                                            .child(icon("info", dp(12.), muted(theme, 0.6))),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .mt_1()
                                .text_lg()
                                .line_height(dp(28.))
                                .font_family(mono_font())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tone.unwrap_or(theme.foreground))
                                .child(value),
                        )
                }),
        )
        .into_any_element()
}

/// The alert lines under a stats grid.
fn errors(messages: Vec<(String, Hsla)>, theme: &Theme) -> Option<AnyElement> {
    if messages.is_empty() {
        return None;
    }
    Some(
        div()
            .flex()
            .flex_col()
            .gap_2()
            .border_t_1()
            .border_color(hairline(theme, 0.6))
            .px_5()
            .py_3()
            .text_xs()
            .line_height(dp(16.))
            .children(messages.into_iter().map(|(message, color)| {
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .text_color(color)
                    .child(div().flex().h(dp(16.)).items_center().child(icon(
                        "triangle-alert",
                        dp(14.),
                        color,
                    )))
                    .child(message)
            }))
            .into_any_element(),
    )
}

struct Column {
    header: &'static str,
    width: f32,
    right: bool,
}

const fn col(header: &'static str, width: f32, right: bool) -> Column {
    Column {
        header,
        width,
        right,
    }
}

/// The settings tables: fixed column fractions, a `min-w` that scrolls sideways when the card
/// is narrower, and an empty row inside the table like the web's `colSpan` cell.
#[allow(clippy::too_many_arguments)]
fn table(
    id: &'static str,
    columns: &[Column],
    rows: Vec<Vec<AnyElement>>,
    empty: &str,
    min_width: f32,
    header_size: f32,
    compact: bool,
    empty_py: f32,
    theme: &Theme,
) -> AnyElement {
    let (pad_x, pad_y) = if compact { (12., 8.) } else { (16., 12.) };
    let last = columns.len() - 1;
    let cell = move |index: usize, column: &Column| {
        div()
            .w(relative(column.width))
            .min_w_0()
            .flex()
            .when(column.right, Styled::justify_end)
            .pl(dp(if index == 0 { 20. } else { pad_x }))
            .pr(dp(if index == last { 20. } else { pad_x }))
    };
    let header = div()
        .flex()
        .items_end()
        .border_b_1()
        .border_color(hairline(theme, 0.6))
        // The sticky `thead`s are `bg-card`; the attribution table's is not.
        .when(compact && id != "attribution-table", |header| {
            header.bg(theme.card)
        })
        .text_size(px(header_size))
        .line_height(dp(if header_size <= 10. { 14. } else { 16. }))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(muted(theme, if header_size <= 10. { 0.65 } else { 0.7 }))
        .children(columns.iter().enumerate().map(|(index, column)| {
            cell(index, column)
                .py(dp(if compact { 8. } else { 10. }))
                .when(column.right, Styled::text_right)
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .when(column.right, Styled::justify_end)
                        .children(column.header.split(' ').map(|word| {
                            div()
                                .mr(px(header_size * 0.35))
                                .child(tracked(&word.to_uppercase(), 0.1))
                        })),
                )
        }));
    let divider = hairline(theme, if compact { 0.5 } else { 0.6 });
    let body: Vec<AnyElement> = if rows.is_empty() {
        vec![
            div()
                .px_5()
                .py(px(empty_py))
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(empty.to_owned())
                .into_any_element(),
        ]
    } else {
        rows.into_iter()
            .enumerate()
            .map(|(row_index, cells)| {
                div()
                    .flex()
                    .items_start()
                    .text_xs()
                    .line_height(dp(16.))
                    .when(row_index > 0, |row| row.border_t_1().border_color(divider))
                    .children(cells.into_iter().zip(columns).enumerate().map(
                        |(index, (content, column))| {
                            cell(index, column).py(px(pad_y)).child(content)
                        },
                    ))
                    .into_any_element()
            })
            .collect()
    };
    div()
        .id(id)
        .w_full()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .child(
            div()
                .flex()
                .flex_col()
                .w_full()
                .min_w(px(min_width))
                .child(header)
                .children(body),
        )
        .into_any_element()
}

fn mono(text: String, color: Hsla) -> AnyElement {
    div()
        .font_family(mono_font())
        .text_color(color)
        .whitespace_nowrap()
        .child(text)
        .into_any_element()
}

fn plain(text: String, color: Hsla) -> AnyElement {
    div()
        .min_w_0()
        .text_color(color)
        .child(text)
        .into_any_element()
}

fn strong(text: String, theme: &Theme) -> AnyElement {
    div()
        .min_w_0()
        .truncate()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(text)
        .into_any_element()
}

/// `SourceStatusBadge`.
fn status_badge(label: &str, status: &str, neutral: Option<&str>, theme: &Theme) -> AnyElement {
    let red = theme.destructive;
    let (fg, border, bg, dot_color) = match (neutral, status) {
        (Some(_), _) => (
            theme.muted_foreground,
            hairline(theme, 0.7),
            widgets::fade(theme.muted, 0.45),
            muted(theme, 0.55),
        ),
        (None, "healthy") => {
            let green: Hsla = rgb(SUCCESS).into();
            (
                theme.success_foreground,
                green.opacity(0.25),
                green.opacity(0.1),
                green,
            )
        }
        (None, "starting" | "degraded") => (
            theme.warning_foreground,
            theme.warning.opacity(0.3),
            theme.warning.opacity(0.1),
            theme.warning,
        ),
        _ => (red, red.opacity(0.3), red.opacity(0.1), red),
    };
    let text = match neutral {
        Some(text) => format!("{label} {text}"),
        None => format!("{label} {status}"),
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(6.))
        .px(dp(10.))
        .py_1()
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_size(dp(10.))
        .line_height(dp(14.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(fg)
        .child(dot(dot_color, 6.))
        .child(tracked(text.trim().to_uppercase().as_str(), 0.1))
        .into_any_element()
}

// ---- render

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let mut sections = resource_telemetry(view, theme, cx);
    sections.push(live_processes(view, theme, cx));
    sections.push(resource_history(view, theme, cx));
    sections.extend(trace_sections(view, theme, cx));
    sections.push(telemetry_export(view, theme, window, cx));
    vec![
        div()
            .flex()
            .flex_col()
            // `gap-10` against the page's `gap-8`.
            .mt_2()
            .gap_10()
            .children(sections)
            .into_any_element(),
    ]
}

fn resource_telemetry(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let snapshot = match view.loaded("telemetry") {
        Some(Load::Ready(value)) => Some(
            value
                .get("snapshot")
                .cloned()
                .unwrap_or_else(|| value.clone()),
        ),
        _ => None,
    };
    let telemetry_error = match view.loaded("telemetry") {
        Some(Load::Failed(error)) => Some(error.clone()),
        _ => None,
    };
    let empty = Value::Null;
    let snap = snapshot.as_ref().unwrap_or(&empty);
    let all = &snap["groups"]["allT3"];
    let has = snapshot.is_some();
    let shown = |text: String| if has { text } else { "...".to_owned() };
    let native_status = snap["health"]["native"]["status"]
        .as_str()
        .unwrap_or("unavailable");

    // Resource monitor.
    let action = div()
        .flex()
        .items_center()
        .gap_2()
        .children(has.then(|| status_badge(t("Native"), native_status, None, theme)))
        .child(sample_label(
            match snap["readAt"].as_str() {
                Some(at) => tr!(
                    "Updated {time}",
                    time = crate::time::relative_ago(at, crate::time::now())
                ),
                None => t("Waiting for sample").to_owned(),
            },
            theme,
        ))
        .child(refresh_button(
            "telemetry-refresh",
            20.,
            theme,
            cx,
            |this, cx| {
                reload(this, "telemetry", cx);
            },
        ))
        .into_any_element();
    let sampling = number(snap, "sampleIntervalMs");
    let footprint = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .px_5()
        .py_4()
        .border_b_1()
        .border_color(hairline(theme, 0.6))
        .bg(linear_gradient(
            90.,
            linear_color_stop(widgets::fade(theme.muted, 0.45), 0.),
            linear_color_stop(widgets::fade(theme.muted, 0.), 1.),
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .child(eyebrow(t("T3 system footprint"), 10., muted(theme, 0.7)))
                .child(
                    div()
                        .mt_1()
                        .max_w(dp(576.))
                        .text_xs()
                        .line_height(dp(19.5))
                        .text_color(theme.muted_foreground)
                        .child(t("Live native counters for the server, providers, terminals, desktop processes, and the monitor itself.")),
                ),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .text_size(dp(11.))
                .line_height(dp(16.))
                .text_color(muted(theme, 0.65))
                .child(dot(
                    if has && sampling > 0. { rgb(SUCCESS).into() } else { muted(theme, 0.55) },
                    6.,
                ))
                .child(if has { sampling_status(sampling) } else { t("Sampling every ...").into() }),
        );
    let write_rate = number(all, "ioWriteBytesPerSecond");
    let speed_limit = some(&snap["speedLimitPercent"]).and_then(Value::as_f64);
    let starts = number(all, "processStarts") as i64;
    let exits = number(all, "processExits") as i64;
    let plural = |count: i64, one: &str, other: &str| {
        format!("{count} {}", if count == 1 { one } else { other })
    };
    #[allow(clippy::type_complexity)]
    let stats: Vec<(&str, &str, String, Option<String>, Option<Hsla>)> = vec![
        (
            "cpu",
            t("Current CPU"),
            shown(format!(
                "{}%",
                cpu_percent(number(all, "currentCpuPercent"))
            )),
            has.then(|| {
                tr!(
                    "{time} observed CPU time",
                    time = cpu_time(number(all, "cpuTimeMs") / 1_000.)
                )
            }),
            None,
        ),
        (
            "memory-stick",
            t("Resident memory"),
            shown(bytes(number(all, "currentRssBytes"))),
            has.then(|| {
                tr!(
                    "{bytes} combined process peaks",
                    bytes = bytes(number(all, "peakRssBytes"))
                )
            }),
            None,
        ),
        (
            "activity",
            t("Process count"),
            shown(format!("{}", number(all, "processCount") as i64)),
            has.then(|| {
                format!(
                    "{} · {}",
                    plural(starts, "start", "starts"),
                    plural(exits, "exit", "exits")
                )
            }),
            None,
        ),
        (
            "hard-drive",
            t("Read throughput"),
            shown(rate(number(all, "ioReadBytesPerSecond"))),
            has.then(|| {
                tr!(
                    "{bytes} observed",
                    bytes = bytes(number(all, "ioReadBytes"))
                )
            }),
            None,
        ),
        (
            "database",
            t("Write throughput"),
            shown(rate(write_rate)),
            has.then(|| {
                tr!(
                    "{bytes} observed",
                    bytes = bytes(number(all, "ioWriteBytes"))
                )
            }),
            if write_rate >= 10. * 1_048_576. {
                Some(theme.destructive)
            } else if write_rate >= 1_048_576. {
                Some(theme.warning_foreground)
            } else {
                None
            },
        ),
        (
            "gauge",
            t("CPU speed limit"),
            shown(
                speed_limit.map_or_else(|| t("Unknown").to_owned(), |limit| format!("{limit:.0}%")),
            ),
            has.then(|| {
                tr!(
                    "{thermalState} thermal state",
                    thermalState = snap["power"]["thermalState"].as_str().unwrap_or("unknown")
                )
            }),
            speed_limit
                .filter(|limit| *limit < 80.)
                .map(|_| theme.warning_foreground),
        ),
    ];
    let divider = hairline(theme, 0.55);
    let icon_stat = |index: usize,
                     (icon_name, label, value, detail, tone): (
        &str,
        &str,
        String,
        Option<String>,
        Option<Hsla>,
    )| {
        div()
            .w(relative(1. / 3.))
            .min_w_0()
            .px_5()
            .py_4()
            // `divide-x divide-y` on a three-column grid.
            .when(index > 0, Styled::border_l_1)
            .when(index > 0, Styled::border_t_1)
            .border_color(divider)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon(icon_name, dp(14.), muted(theme, 0.55)))
                    .child(eyebrow(label, 10., muted(theme, 0.7))),
            )
            .child(
                div()
                    .mt(dp(10.))
                    .text_size(dp(24.))
                    .line_height(dp(32.))
                    .font_family(mono_font())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(tone.unwrap_or(theme.foreground))
                    .child(tracked(&value, -0.05)),
            )
            .children(detail.map(|detail| {
                div()
                    .mt(dp(6.))
                    .truncate()
                    .text_size(dp(10.))
                    .line_height(dp(14.))
                    .text_color(muted(theme, 0.6))
                    .child(detail)
            }))
    };
    let mut stats = stats.into_iter().enumerate();
    let first_row: Vec<_> = stats
        .by_ref()
        .take(3)
        .map(|(index, stat)| icon_stat(index, stat))
        .collect();
    let second_row: Vec<_> = stats.map(|(index, stat)| icon_stat(index, stat)).collect();
    let aggregate = |key: &str, label: &str, accent: Hsla, index: usize| {
        let group = &snap["groups"][key];
        let count = number(group, "processCount") as i64;
        let pair = |label: &str, value: String| {
            div()
                .min_w_0()
                .child(eyebrow(label, 10., muted(theme, 0.45)))
                .child(
                    div()
                        .truncate()
                        .font_family(mono_font())
                        .text_xs()
                        .line_height(dp(16.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground.opacity(0.9))
                        .child(value),
                )
        };
        div()
            .relative()
            .w(relative(1. / 3.))
            .min_w_0()
            .px_5()
            .py_4()
            .when(index > 0, |cell| {
                cell.border_l_1().border_color(hairline(theme, 0.6))
            })
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_5()
                    .right_5()
                    .h(dp(2.))
                    .rounded_full()
                    .bg(accent.opacity(0.8 * 0.75)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(eyebrow(label, 10., muted(theme, 0.75)))
                    .child(
                        div()
                            .px(dp(6.))
                            .py(dp(2.))
                            .rounded(dp(6.))
                            .bg(widgets::fade(theme.muted, 0.55))
                            .font_family(mono_font())
                            .text_size(dp(10.))
                            .line_height(dp(14.))
                            .text_color(muted(theme, 0.7))
                            .child(plural(count, "process", "processes")),
                    ),
            )
            .child(
                div()
                    .mt(dp(14.))
                    .flex()
                    .flex_col()
                    .gap(dp(10.))
                    .child(
                        div()
                            .flex()
                            .gap_4()
                            .child(
                                pair(
                                    t("CPU"),
                                    format!("{}%", cpu_percent(number(group, "currentCpuPercent"))),
                                )
                                .flex_1(),
                            )
                            .child(
                                pair(t("Memory"), bytes(number(group, "currentRssBytes"))).flex_1(),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_4()
                            .child(
                                pair(t("Read"), rate(number(group, "ioReadBytesPerSecond")))
                                    .flex_1(),
                            )
                            .child(
                                pair(
                                    crate::i18n::meaning(0x5a79_186d_58d2_f394, "Write"),
                                    rate(number(group, "ioWriteBytesPerSecond")),
                                )
                                .flex_1(),
                            ),
                    ),
            )
    };
    let monitor_body = div()
        .flex()
        .flex_col()
        .child(footprint)
        .child(div().flex().children(first_row))
        .child(div().flex().children(second_row))
        .children(telemetry_error.clone().map(|error| {
            div()
                .flex()
                .items_start()
                .gap_2()
                .border_t_1()
                .border_color(theme.destructive.opacity(0.2))
                .bg(theme.destructive.opacity(0.05))
                .px_5()
                .py_3()
                .text_xs()
                .text_color(theme.destructive)
                .child(icon("triangle-alert", dp(14.), theme.destructive))
                .child(error)
        }))
        .children(has.then(|| {
            div()
                .flex()
                .border_t_1()
                .border_color(hairline(theme, 0.6))
                .bg(widgets::fade(theme.muted, 0.1))
                .child(aggregate(
                    "backend",
                    t("Backend + agents"),
                    rgb(SUCCESS).into(),
                    0,
                ))
                .child(aggregate("electron", t("Desktop"), rgb(INFO).into(), 1))
                .child(aggregate(
                    "monitor",
                    t("Monitor overhead"),
                    theme.warning,
                    2,
                ))
        }))
        .into_any_element();
    let monitor = section(
        "resource-monitor",
        Some("activity"),
        t("Resource monitor"),
        Some(action),
        monitor_body,
        theme,
    );

    // Host & collection.
    let needs_retry = (!has && telemetry_error.is_some())
        || matches!(native_status, "degraded" | "unavailable" | "stopped");
    let retrying = view.scratch.contains_key("diag-retrying");
    let retry = needs_retry.then(|| {
        widgets::outline_button(
            "telemetry-retry",
            Some("refresh-cw"),
            t("Retry monitor"),
            true,
            theme,
        )
        .when(retrying, |button| button.opacity(0.64))
        .on_click(cx.listener(|this, _, _, cx| {
            if this.scratch.contains_key("diag-retrying") {
                return;
            }
            this.scratch.insert("diag-retrying".into(), json!(true));
            cx.notify();
            let view = cx.entity().downgrade();
            this.session.update(cx, |session, cx| {
                session.rpc(
                    "server.retryResourceTelemetry",
                    json!({}),
                    cx,
                    move |_, result, cx| {
                        cx.defer(move |cx| {
                            let _ = view.update(cx, |this, cx| {
                                this.scratch.remove("diag-retrying");
                                match result {
                                    Ok(_) => {
                                        this.data.remove("telemetry");
                                        this.data.remove("telemetry-history");
                                        load(this, cx);
                                    }
                                    Err(error) => crate::toast::show(
                                        crate::toast::Toast::new(
                                            crate::toast::Kind::Error,
                                            t("Could not restart resource monitor"),
                                        )
                                        .description(error),
                                        cx,
                                    ),
                                }
                                cx.notify();
                            });
                        });
                    },
                );
            });
        }))
        .into_any_element()
    });
    let power = &snap["power"];
    let known = |key: &str| power[key].as_str().is_some_and(|state| state != "unknown");
    let host_signal = has
        && (known("onBattery")
            || known("lowPowerMode")
            || known("idle")
            || known("locked")
            || known("thermalState"));
    let column_title = |icon_name: &str, label: &str| {
        div()
            .mb_3()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex()
                    .size(dp(24.))
                    .items_center()
                    .justify_center()
                    .rounded(dp(6.))
                    .bg(widgets::fade(theme.muted, 0.6))
                    .child(icon(icon_name, dp(14.), muted(theme, 0.7))),
            )
            .child(eyebrow(label, 10., muted(theme, 0.7)))
    };
    let detail_row = |index: usize, label: &str, value: String, color: Option<Hsla>| {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .py(dp(10.))
            .when(index > 0, |row| {
                row.border_t_1().border_color(hairline(theme, 0.5))
            })
            .child(
                div()
                    .text_size(dp(11.))
                    .line_height(dp(16.))
                    .text_color(muted(theme, 0.75))
                    .child(label.to_owned()),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_family(mono_font())
                    .text_size(dp(11.))
                    .line_height(dp(16.))
                    .text_color(color.unwrap_or(theme.foreground.opacity(0.85)))
                    .child(value),
            )
            .into_any_element()
    };
    let bool_label = |key: &str, yes: &str, no: &str| match power[key].as_str() {
        Some("true") => yes.to_owned(),
        Some("false") => no.to_owned(),
        _ => t("Unknown").to_owned(),
    };
    let host: Vec<AnyElement> = if host_signal {
        let idle_seconds = power["idleSeconds"].as_f64();
        let thermal = power["thermalState"]
            .as_str()
            .unwrap_or("unknown")
            .to_owned();
        vec![
            detail_row(
                0,
                t("Power source"),
                bool_label("onBattery", t("Battery"), t("External power")),
                None,
            ),
            detail_row(
                1,
                t("Low power mode"),
                bool_label("lowPowerMode", t("Enabled"), t("Disabled")),
                None,
            ),
            detail_row(
                2,
                t("Idle"),
                format!(
                    "{}{}",
                    bool_label(
                        "idle",
                        crate::i18n::meaning(0x8d60_a0a2_7c14_6cab, "Idle"),
                        crate::i18n::meaning(0x2cca_418a_60f6_3106, "Active")
                    ),
                    idle_seconds.map_or(String::new(), |seconds| format!(
                        " · {}s",
                        seconds.round() as i64
                    ))
                ),
                None,
            ),
            detail_row(
                3,
                t("Session"),
                if power["suspended"].as_bool() == Some(true) {
                    t("Suspended").into()
                } else {
                    bool_label("locked", t("Locked"), t("Unlocked"))
                },
                None,
            ),
            detail_row(
                4,
                t("Thermal"),
                thermal.clone(),
                matches!(thermal.as_str(), "serious" | "critical").then_some(theme.destructive),
            ),
        ]
    } else {
        vec![
            div()
                .rounded(dp(12.))
                .border_1()
                .border_dashed()
                .border_color(hairline(theme, 0.7))
                .bg(widgets::fade(theme.muted, 0.2))
                .px_4()
                .py_5()
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(t("Desktop host signals not connected")),
                )
                .child(
                    div()
                        .mt(dp(6.))
                        .max_w(dp(384.))
                        .text_size(dp(11.))
                        .line_height(dp(17.875))
                        .text_color(muted(theme, 0.7))
                        .child(t("Power, idle, lock, and thermal state are supplied by the desktop host. Process telemetry remains fully active in this browser session.")),
                )
                .into_any_element(),
        ]
    };
    let health = &snap["health"];
    let health_source = |index: usize, label: &str, source: &Value| {
        let status = source["status"].as_str().unwrap_or("unavailable");
        let error = some(&source["lastError"]).and_then(Value::as_str);
        let in_browser =
            status == "unavailable" && error.is_some_and(|error| error.contains("'web' mode"));
        div()
            .flex()
            .items_start()
            .justify_between()
            .gap_4()
            .py_3()
            .when(index > 0, |row| {
                row.border_t_1().border_color(hairline(theme, 0.5))
            })
            .child(
                div()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .line_height(dp(20.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(label.to_owned()),
                    )
                    .child(
                        div()
                            .mt_1()
                            .text_size(dp(11.))
                            .line_height(dp(17.875))
                            .text_color(muted(theme, 0.65))
                            .child(if in_browser {
                                t("Available when this page runs inside the desktop app.")
                                    .to_owned()
                            } else {
                                error.unwrap_or(t("No reported errors")).to_owned()
                            }),
                    ),
            )
            .child(status_badge(
                "",
                status,
                in_browser.then_some(t("Desktop only")),
                theme,
            ))
            .into_any_element()
    };
    let collection: Vec<AnyElement> = if has {
        let sidecar = some(&health["sidecarVersion"])
            .and_then(Value::as_str)
            .map_or_else(
                || t("Unavailable").to_owned(),
                |version| {
                    format!(
                        "{version}{}",
                        some(&health["sidecarPid"])
                            .and_then(Value::as_i64)
                            .map_or(String::new(), |pid| format!(" · PID {pid}"))
                    )
                },
            );
        let inaccessible = number(health, "inaccessibleProcessCount") as i64;
        vec![
            health_source(0, t("Native process monitor"), &health["native"]),
            health_source(1, t("Electron main process"), &health["desktop"]),
            detail_row(
                2,
                t("Collection time"),
                duration_micros(number(health, "collectionDurationMicros")),
                None,
            ),
            detail_row(
                3,
                t("Process scan"),
                tr!(
                    "{retained}/{scanned} retained",
                    retained = number(health, "retainedProcessCount") as i64,
                    scanned = number(health, "scannedProcessCount") as i64
                ),
                None,
            ),
            detail_row(
                4,
                t("Inaccessible"),
                inaccessible.to_string(),
                (inaccessible > 0).then_some(theme.warning_foreground),
            ),
            detail_row(5, t("Sidecar"), sidecar, None),
            detail_row(
                6,
                t("Restarts"),
                (number(health, "restartCount") as i64).to_string(),
                None,
            ),
        ]
    } else {
        vec![
            div()
                .py_4()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(t("Waiting for collector health."))
                .into_any_element(),
        ]
    };
    let host_body = div()
        .flex()
        .child(
            div()
                .w(relative(0.5))
                .min_w_0()
                .px_5()
                .py_4()
                .child(column_title("battery", t("Host state")))
                .children(host),
        )
        .child(
            div()
                .w(relative(0.5))
                .min_w_0()
                .px_5()
                .py_4()
                .border_l_1()
                .border_color(hairline(theme, 0.6))
                .child(column_title("gauge", t("Collection health")))
                .children(collection),
        )
        .into_any_element();
    let host_section = section(
        "host-collection",
        Some("gauge"),
        t("Host & collection"),
        retry,
        host_body,
        theme,
    );

    // Resource timeline.
    let history = match view.loaded("telemetry-history") {
        Some(Load::Ready(value)) => value.clone(),
        _ => Value::Null,
    };
    let history_error = match view.loaded("telemetry-history") {
        Some(Load::Failed(error)) => Some(error.clone()),
        _ => None,
    };
    let timeline_action = div()
        .flex()
        .items_center()
        .gap_2()
        .child(window_selector(
            "timeline-window",
            "diag-timeline-window",
            "telemetry-history",
            &TIMELINE_WINDOWS,
            view,
            theme,
            cx,
        ))
        .child(refresh_button(
            "timeline-refresh",
            20.,
            theme,
            cx,
            |this, cx| {
                reload(this, "telemetry-history", cx);
            },
        ))
        .into_any_element();
    let buckets: Vec<Value> = history["buckets"].as_array().cloned().unwrap_or_default();
    let max_cpu = buckets
        .iter()
        .map(|bucket| number(bucket, "avgCpuPercent"))
        .fold(1f64, f64::max);
    let max_io = buckets
        .iter()
        .map(|bucket| number(bucket, "ioReadBytes") + number(bucket, "ioWriteBytes"))
        .fold(1f64, f64::max);
    let bar_height = |value: f64, max: f64, minimum: f64| {
        if value <= 0. {
            0.
        } else {
            (value / max.max(1.) * 100.).max(minimum)
        }
    };
    let legend = |color: Hsla, label: &str| {
        div()
            .flex()
            .items_center()
            .gap(dp(6.))
            .child(div().h(dp(6.)).w(dp(12.)).rounded_full().bg(color))
            .child(label.to_owned())
    };
    let info: Hsla = rgb(INFO).into();
    let chart = div()
        .border_t_1()
        .border_color(hairline(theme, 0.6))
        .px_5()
        .py_4()
        .child(
            div()
                .mb_3()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x_4()
                .gap_y_1()
                .text_size(dp(10.))
                .line_height(dp(14.))
                .text_color(muted(theme, 0.65))
                .child(legend(theme.foreground.opacity(0.7), t("CPU average")))
                .child(legend(info.opacity(0.7), t("I/O reads")))
                .child(legend(theme.warning.opacity(0.8), t("I/O writes"))),
        )
        .child(
            div()
                .flex()
                .items_end()
                .gap_1()
                .h(dp(128.))
                .overflow_hidden()
                .rounded(dp(10.))
                .border_1()
                .border_color(hairline(theme, 0.4))
                .bg(widgets::fade(theme.muted, 0.08))
                .px_2()
                .pt_3()
                .pb_2()
                .children(buckets.iter().map(|bucket| {
                    let bar = |height: f64, color: Hsla| {
                        div()
                            .flex_1()
                            .h(relative(height as f32 / 100.))
                            .rounded_t(dp(2.))
                            .bg(color)
                    };
                    div()
                        .flex()
                        .flex_1()
                        .min_w(dp(4.))
                        .h_full()
                        .items_end()
                        .gap(px(1.))
                        .child(bar(
                            bar_height(number(bucket, "avgCpuPercent"), max_cpu, 2.),
                            theme.foreground.opacity(0.65),
                        ))
                        .child(bar(
                            bar_height(number(bucket, "ioReadBytes"), max_io, 1.),
                            info.opacity(0.7),
                        ))
                        .child(bar(
                            bar_height(number(bucket, "ioWriteBytes"), max_io, 1.),
                            theme.warning.opacity(0.8),
                        ))
                })),
        );
    let category = |value: &Value| -> &'static str {
        match value["category"].as_str().unwrap_or_default() {
            "server" => t("Server"),
            "server-child" => t("Backend child"),
            "provider-root" => t("Provider"),
            "terminal-root" => t("Terminal"),
            "electron-main" => t("Electron main"),
            "electron-renderer" => t("Renderer"),
            "electron-gpu" => "GPU",
            "electron-utility" => t("Electron utility"),
            "resource-monitor" => t("Monitor"),
            _ => t("T3 process"),
        }
    };
    let category_cell = |value: &Value| {
        div()
            .truncate()
            .text_size(dp(11.))
            .text_color(theme.muted_foreground)
            .child(category(value))
            .into_any_element()
    };
    let history_rows: Vec<Vec<AnyElement>> = history["topProcesses"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|process| {
            let name = process["name"]
                .as_str()
                .filter(|name| !name.is_empty())
                .or(process["command"].as_str())
                .unwrap_or_default();
            vec![
                strong(name.to_owned(), theme),
                category_cell(process),
                mono(
                    cpu_time(number(process, "cpuTimeMs") / 1_000.),
                    theme.foreground,
                ),
                mono(
                    format!("{}%", cpu_percent(number(process, "maxCpuPercent"))),
                    theme.foreground,
                ),
                mono(bytes(number(process, "peakRssBytes")), theme.foreground),
                mono(bytes(number(process, "ioReadBytes")), theme.info_foreground),
                mono(
                    bytes(number(process, "ioWriteBytes")),
                    theme.warning_foreground,
                ),
                mono(
                    (number(process, "sampleCount") as i64).to_string(),
                    theme.muted_foreground,
                ),
                mono(
                    (number(&process["identity"], "pid") as i64).to_string(),
                    theme.muted_foreground,
                ),
            ]
        })
        .collect();
    let timeline_body = div()
        .flex()
        .flex_col()
        .children(history_error.map(|error| {
            div()
                .flex()
                .items_start()
                .gap_2()
                .border_b_1()
                .border_color(theme.destructive.opacity(0.2))
                .bg(theme.destructive.opacity(0.05))
                .px_5()
                .py_3()
                .text_xs()
                .text_color(theme.destructive)
                .child(icon("triangle-alert", dp(14.), theme.destructive))
                .child(error)
        }))
        .child(chart)
        .child(
            div()
                .border_t_1()
                .border_color(hairline(theme, 0.6))
                .child(table(
                    "timeline-table",
                    &[
                        col(t("Process"), 0.24, false),
                        col(t("Category"), 0.11, false),
                        col(t("CPU Time"), 0.10, true),
                        col(t("Peak CPU"), 0.10, true),
                        col(t("Peak Mem"), 0.11, true),
                        col(t("Read"), 0.11, true),
                        col(
                            crate::i18n::meaning(0x5a79_186d_58d2_f394, "Write"),
                            0.11,
                            true,
                        ),
                        col(t("Samples"), 0.07, true),
                        col(t("PID"), 0.05, true),
                    ],
                    history_rows,
                    t("No retained process samples in this window."),
                    1020.,
                    10.,
                    true,
                    20.,
                    theme,
                )),
        )
        .into_any_element();
    let timeline = section(
        "resource-timeline",
        Some("hard-drive"),
        t("Resource timeline"),
        Some(timeline_action),
        timeline_body,
        theme,
    );

    // Live process tree.
    let processes: Vec<Value> = snap["processes"].as_array().cloned().unwrap_or_default();
    let key_of = |process: &Value| {
        format!(
            "{}:{}",
            number(&process["identity"], "pid") as i64,
            number(&process["identity"], "startTimeMs") as i64
        )
    };
    let collapsed = |key: &str| {
        view.unfolded
            .contains(&format!("diag-tree-collapsed-{key}"))
    };
    // `visibleResourceTelemetryProcesses`: hide descendants of collapsed rows; depth-0 rows are roots.
    let mut hidden = std::collections::HashSet::new();
    let mut stack: Vec<i64> = processes
        .iter()
        .filter(|process| collapsed(&key_of(process)))
        .map(|process| number(&process["identity"], "pid") as i64)
        .collect();
    while let Some(pid) = stack.pop() {
        for child in processes
            .iter()
            .filter(|process| number(process, "ppid") as i64 == pid)
        {
            if number(child, "depth") as i64 == 0 || !hidden.insert(key_of(child)) {
                continue;
            }
            stack.push(number(&child["identity"], "pid") as i64);
        }
    }
    let tree_rows: Vec<Vec<AnyElement>> = processes
        .iter()
        .filter(|process| !hidden.contains(&key_of(process)))
        .map(|process| {
            let key = key_of(process);
            let is_collapsed = collapsed(&key);
            let has_children = process["childPids"]
                .as_array()
                .is_some_and(|children| !children.is_empty());
            let category_key = process["category"].as_str().unwrap_or_default();
            let dot_color: Hsla = if category_key == "resource-monitor" {
                theme.warning
            } else if category_key.starts_with("electron-") {
                rgb(INFO).into()
            } else if category_key == "server" {
                rgb(VIOLET).into()
            } else {
                rgb(SUCCESS).into()
            };
            let name = process["name"]
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .map_or_else(
                    || process_name(process["command"].as_str().unwrap_or_default()),
                    str::to_owned,
                );
            let fold_id = format!("diag-tree-collapsed-{key}");
            let signalable = matches!(
                category_key,
                "server-child" | "provider-root" | "terminal-root"
            );
            vec![
                tree_name(
                    SharedString::from(format!("diag-tree-toggle-{key}")),
                    &name,
                    (number(process, "depth") as i64).min(7),
                    has_children.then_some(is_collapsed),
                    dot_color,
                    theme,
                    cx,
                    move |this, cx| this.toggle_fold(&fold_id, cx),
                ),
                category_cell(process),
                mono(
                    format!("{}%", cpu_percent(number(process, "cpuPercent"))),
                    theme.foreground,
                ),
                mono(
                    cpu_time(number(process, "cpuTimeMs") / 1_000.),
                    theme.foreground,
                ),
                mono(bytes(number(process, "residentBytes")), theme.foreground),
                mono(
                    rate(number(process, "ioReadBytesPerSecond")),
                    theme.info_foreground,
                ),
                mono(
                    rate(number(process, "ioWriteBytesPerSecond")),
                    theme.warning_foreground,
                ),
                mono(
                    bytes(number(process, "ioReadBytes")),
                    theme.muted_foreground,
                ),
                mono(
                    bytes(number(process, "ioWriteBytes")),
                    theme.muted_foreground,
                ),
                mono(
                    (number(&process["identity"], "pid") as i64).to_string(),
                    theme.muted_foreground,
                ),
                if signalable {
                    signal_actions(
                        &key,
                        number(&process["identity"], "pid") as i64,
                        number(&process["identity"], "startTimeMs") as i64,
                        "telemetry",
                        theme,
                        cx,
                    )
                } else {
                    div()
                        .text_size(dp(10.))
                        .text_color(muted(theme, 0.35))
                        .child("-")
                        .into_any_element()
                },
            ]
        })
        .collect();
    let tree_action =
        has.then(|| {
            div()
                .flex()
                .text_size(dp(10.))
                .line_height(dp(14.))
                .text_color(muted(theme, 0.55))
                .child(
                    crate::i18n::around(tr_pieces!("Identity: PID + start time"))[0]
                        .trim_end()
                        .to_owned()
                        + "\u{a0}",
                )
                .child(div().font_family(mono_font()).child(
                    crate::i18n::around(tr_pieces!("Identity: PID + start time"))[1].clone(),
                ))
                .into_any_element()
        });
    let tree_body = div()
        .border_t_1()
        .border_color(hairline(theme, 0.6))
        .child(table(
            "tree-table",
            &[
                col(t("Process"), 0.20, false),
                col(t("Category"), 0.10, false),
                col(t("CPU"), 0.07, true),
                col(t("CPU Time"), 0.08, true),
                col(t("Memory"), 0.09, true),
                col(t("Read/s"), 0.09, true),
                col(t("Write/s"), 0.09, true),
                col(t("Read Total"), 0.10, true),
                col(t("Write Total"), 0.08, true),
                col(t("PID"), 0.06, true),
                col(t("Kill"), 0.04, true),
            ],
            tree_rows,
            t("Waiting for the native process monitor."),
            1320.,
            10.,
            true,
            20.,
            theme,
        ))
        .into_any_element();
    let tree = section(
        "process-tree",
        Some("cpu"),
        t("Live process tree"),
        tree_action,
        tree_body,
        theme,
    );

    // Instrumented application I/O.
    let attribution_rows: Vec<Vec<AnyElement>> = snap["attribution"]["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            vec![
                strong(
                    entry["component"].as_str().unwrap_or_default().to_owned(),
                    theme,
                ),
                plain(
                    entry["operation"].as_str().unwrap_or_default().to_owned(),
                    theme.muted_foreground,
                ),
                mono(
                    bytes(number(entry, "logicalReadBytes")),
                    theme.info_foreground,
                ),
                mono(
                    bytes(number(entry, "logicalWriteBytes")),
                    theme.warning_foreground,
                ),
                mono(
                    (number(entry, "count") as i64).to_string(),
                    theme.foreground,
                ),
                mono(
                    format!(
                        "{}s",
                        duration_seconds(number(entry, "durationMs") / 1_000.)
                    ),
                    theme.muted_foreground,
                ),
            ]
        })
        .collect();
    let io_action = div()
        .text_size(dp(10.))
        .line_height(dp(14.))
        .text_color(muted(theme, 0.55))
        .child(t("Logical bytes by operation"))
        .into_any_element();
    let io_body = div()
        .flex()
        .flex_col()
        .child(
            div()
                .bg(widgets::fade(theme.muted, 0.15))
                .px_5()
                .py_3()
                .text_size(dp(11.))
                .line_height(dp(17.875))
                .text_color(theme.muted_foreground)
                .child(t("Native counters identify which process is reading or writing. These application-level counters identify known T3 operations so process spikes can be correlated with specific persistence and logging paths.")),
        )
        .child(div().border_t_1().border_color(hairline(theme, 0.6)).child(table(
            "attribution-table",
            &[
                col(t("Component"), 0.22, false),
                col(t("Operation"), 0.28, false),
                col(t("Logical Read"), 0.14, true),
                col(t("Logical Write"), 0.14, true),
                col(t("Count"), 0.10, true),
                col(t("Time"), 0.12, true),
            ],
            attribution_rows,
            t("No instrumented application I/O has been recorded yet."),
            720.,
            10.,
            true,
            20.,
            theme,
        )))
        .into_any_element();
    let io = section(
        "instrumented-io",
        Some("database"),
        t("Instrumented application I/O"),
        Some(io_action),
        io_body,
        theme,
    );

    vec![monitor, host_section, timeline, tree, io]
}

/// `ProcessTreeName` / `ProcessNameCell`: indent, chevron, category dot, basename.
#[allow(clippy::too_many_arguments)]
fn tree_name(
    id: SharedString,
    name: &str,
    depth: i64,
    collapsed: Option<bool>,
    dot_color: Hsla,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
    on_toggle: impl Fn(&mut SettingsView, &mut Context<SettingsView>) + 'static,
) -> AnyElement {
    let hover = theme.accent;
    div()
        .flex()
        .items_center()
        .gap_2()
        .min_w_0()
        .pl(px(depth as f32 * 10.))
        .child(match collapsed {
            Some(collapsed) => div()
                .id(id)
                .flex()
                .flex_none()
                .size(dp(20.))
                .items_center()
                .justify_center()
                .rounded(dp(6.))
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .child(icon(
                    if collapsed {
                        "chevron-right"
                    } else {
                        "chevron-down"
                    },
                    dp(14.),
                    theme.muted_foreground,
                ))
                .on_click(cx.listener(move |this, _, _, cx| on_toggle(this, cx)))
                .into_any_element(),
            None => div().flex_none().size(dp(20.)).into_any_element(),
        })
        .child(dot(dot_color, 6.))
        .child(strong(name.to_owned(), theme))
        .into_any_element()
}

/// `ProcessSignalActions`: INT and KILL, KILL behind a confirm.
fn signal_actions(
    key: &str,
    pid: i64,
    start_time: i64,
    refresh_key: &'static str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let busy = view_busy(key);
    let button = |signal: &'static str, label: &'static str, color: Hsla| {
        let busy = busy.clone();
        div()
            .id(SharedString::from(format!("diag-signal-{signal}-{key}")))
            .px_1()
            .rounded(dp(4.))
            .text_xs()
            .line_height(dp(16.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(color)
            .cursor_pointer()
            .hover(Styled::underline)
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.scratch.contains_key(&busy) {
                    return;
                }
                let busy = busy.clone();
                let send = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
                    this.scratch.insert(busy.clone(), json!(true));
                    let view = cx.entity().downgrade();
                    let busy = busy.clone();
                    this.session.update(cx, |session, cx| {
                        session.rpc(
                            "server.signalProcess",
                            json!({ "pid": pid, "startTimeMs": start_time, "signal": signal }),
                            cx,
                            move |_, result, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.scratch.remove(&busy);
                                    let failure = match &result {
                                        Err(error) => Some(error.clone()),
                                        Ok(value) if value["signaled"].as_bool() == Some(false) => {
                                            Some(
                                                some(&value["message"])
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("Failed to send the signal.")
                                                    .to_owned(),
                                            )
                                        }
                                        Ok(_) => None,
                                    };
                                    if let Some(message) = failure {
                                        crate::toast::show(
                                            crate::toast::Toast::new(
                                                crate::toast::Kind::Error,
                                                tr!("Could not send {signal}", signal),
                                            )
                                            .description(message),
                                            cx,
                                        );
                                    }
                                    reload(this, refresh_key, cx);
                                });
                            },
                        );
                    });
                    cx.notify();
                };
                if signal == "SIGKILL" {
                    this.confirm(
                        tr!(
                            "Send SIGKILL to process {pid}? This cannot be handled by the process.",
                            pid
                        ),
                        "",
                        send,
                        cx,
                    );
                } else {
                    send(this, cx);
                }
            }))
    };
    div()
        .flex()
        .items_center()
        .justify_end()
        .gap(dp(6.))
        .child(button("SIGINT", "INT", theme.muted_foreground))
        .child(button("SIGKILL", "KILL", theme.destructive))
        .into_any_element()
}

fn view_busy(key: &str) -> String {
    format!("diag-signaling-{key}")
}

fn live_processes(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let load = view.loaded("process-diagnostics");
    let data = match load {
        Some(Load::Ready(value)) => Some(value.clone()),
        _ => None,
    };
    let failure = match load {
        Some(Load::Failed(error)) => Some(error.clone()),
        _ => None,
    };
    let loading = matches!(load, Some(Load::Loading) | None);
    let action = div()
        .flex()
        .items_center()
        .gap(dp(6.))
        .child(last_checked(read_at(load), theme))
        .child(refresh_button(
            "processes-refresh",
            24.,
            theme,
            cx,
            |this, cx| {
                reload(this, "process-diagnostics", cx);
            },
        ))
        .into_any_element();
    let empty = Value::Null;
    let snap = data.as_ref().unwrap_or(&empty);
    let has = data.is_some();
    let shown = |text: String| if has { text } else { "...".to_owned() };
    let stats = stats_grid(
        vec![
            (
                t("Child Processes"),
                shown((number(snap, "processCount") as i64).to_string()),
                false,
                None,
            ),
            (
                t("CPU"),
                shown(format!("{}%", cpu_percent(number(snap, "totalCpuPercent")))),
                true,
                None,
            ),
            (
                t("Memory"),
                shown(bytes(number(snap, "totalRssBytes"))),
                true,
                None,
            ),
            (
                t("Server PID"),
                shown((number(snap, "serverPid") as i64).to_string()),
                false,
                None,
            ),
        ],
        theme,
    );
    let mut messages = Vec::new();
    if let Some(error) = some(&snap["error"]).and_then(|error| error["message"].as_str()) {
        messages.push((error.to_owned(), theme.destructive));
    }
    if let Some(error) = failure {
        messages.push((error, theme.destructive));
    }
    let processes: Vec<Value> = snap["processes"].as_array().cloned().unwrap_or_default();
    let collapsed = |pid: i64| {
        view.unfolded
            .contains(&format!("diag-proc-collapsed-{pid}"))
    };
    let mut hidden_depth: Option<i64> = None;
    let mut rows = Vec::new();
    for process in &processes {
        let depth = number(process, "depth") as i64;
        if let Some(hidden) = hidden_depth {
            if depth > hidden {
                continue;
            }
            hidden_depth = None;
        }
        let pid = number(process, "pid") as i64;
        if collapsed(pid) {
            hidden_depth = Some(depth);
        }
        let command = process["command"].as_str().unwrap_or_default().to_owned();
        let kind = if depth > 0 {
            t("Subprocess")
        } else if ["codex", "claude", "opencode", "cursor"]
            .iter()
            .any(|agent| {
                command
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|word| word.eq_ignore_ascii_case(agent))
            })
        {
            t("Agent")
        } else {
            t("Process")
        };
        let has_children = process["childPids"]
            .as_array()
            .is_some_and(|children| !children.is_empty());
        let fold_id = format!("diag-proc-collapsed-{pid}");
        rows.push(vec![
            tree_name(
                SharedString::from(format!("diag-proc-toggle-{pid}")),
                &process_name(&command),
                depth.min(6),
                has_children.then_some(collapsed(pid)),
                Hsla::from(rgb(SUCCESS)).opacity(0.8),
                theme,
                cx,
                move |this, cx| this.toggle_fold(&fold_id, cx),
            ),
            mono(
                format!("{}%", cpu_percent(number(process, "cpuPercent"))),
                theme.foreground,
            ),
            mono(bytes(number(process, "rssBytes")), theme.foreground),
            div()
                .truncate()
                .text_color(theme.muted_foreground)
                .child(command)
                .into_any_element(),
            mono(pid.to_string(), theme.muted_foreground),
            div()
                .truncate()
                .text_color(theme.muted_foreground)
                .child(kind)
                .into_any_element(),
            signal_actions(
                &pid.to_string(),
                pid,
                number(process, "startTimeMs") as i64,
                "process-diagnostics",
                theme,
                cx,
            ),
        ]);
    }
    let body = div()
        .flex()
        .flex_col()
        .child(stats)
        .children(errors(messages, theme))
        .child(
            div()
                .border_t_1()
                .border_color(hairline(theme, 0.6))
                .child(table(
                    "processes-table",
                    &[
                        col(t("Name"), 0.24, false),
                        col(t("CPU"), 0.08, true),
                        col(t("Memory"), 0.10, true),
                        col(t("Command"), 0.33, false),
                        col(t("PID"), 0.08, true),
                        col(t("Type"), 0.11, false),
                        col(t("Kill"), 0.06, true),
                    ],
                    rows,
                    if loading {
                        t("Loading live processes...")
                    } else {
                        t("No live descendant processes found.")
                    },
                    1040.,
                    11.,
                    true,
                    16.,
                    theme,
                )),
        )
        .into_any_element();
    section(
        "live-processes",
        None,
        t("Live Processes"),
        Some(action),
        body,
        theme,
    )
}

fn resource_history(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let load = view.loaded("process-history");
    let data = match load {
        Some(Load::Ready(value)) => Some(value.clone()),
        _ => None,
    };
    let failure = match load {
        Some(Load::Failed(error)) => Some(error.clone()),
        _ => None,
    };
    let loading = matches!(load, Some(Load::Loading) | None);
    let checked = read_at(load);
    let action = div()
        .flex()
        .items_center()
        .gap(dp(6.))
        .child(window_selector(
            "history-window",
            "diag-history-window",
            "process-history",
            &HISTORY_WINDOWS,
            view,
            theme,
            cx,
        ))
        .child(last_checked(checked, theme))
        .child(refresh_button(
            "history-refresh",
            24.,
            theme,
            cx,
            |this, cx| {
                reload(this, "process-history", cx);
            },
        ))
        .into_any_element();
    let empty = Value::Null;
    let snap = data.as_ref().unwrap_or(&empty);
    let has = data.is_some();
    let shown = |text: String| if has { text } else { "...".to_owned() };
    let interval = number(snap, "sampleIntervalMs");
    let top: Vec<Value> = snap["topProcesses"].as_array().cloned().unwrap_or_default();
    let stats = stats_grid(
        vec![
            (
                t("CPU Time"),
                shown(cpu_time(number(snap, "totalCpuSecondsApprox"))),
                true,
                None,
            ),
            (
                t("Samples"),
                shown((number(snap, "retainedSampleCount") as i64).to_string()),
                true,
                None,
            ),
            (
                t("Interval"),
                shown(if interval == 0. {
                    t("On demand").into()
                } else {
                    diagnostics_duration(interval)
                }),
                false,
                None,
            ),
            (t("Processes"), shown(top.len().to_string()), false, None),
        ],
        theme,
    );
    let mut messages = Vec::new();
    if let Some(error) = some(&snap["error"]).and_then(|error| error["message"].as_str()) {
        messages.push((error.to_owned(), theme.destructive));
    }
    if let Some(error) = failure {
        messages.push((error, theme.destructive));
    }
    let buckets: Vec<Value> = snap["buckets"].as_array().cloned().unwrap_or_default();
    let max_cpu = buckets
        .iter()
        .map(|bucket| number(bucket, "maxCpuPercent"))
        .fold(1f64, f64::max);
    let chart = div()
        .border_t_1()
        .border_color(hairline(theme, 0.6))
        .px_5()
        .py_3()
        .child(
            div()
                .flex()
                .items_end()
                .gap_1()
                .h(dp(112.))
                .overflow_hidden()
                .rounded(dp(2.))
                .bg(widgets::fade(theme.muted, 0.1))
                .p_2()
                .children(buckets.iter().map(|bucket| {
                    let peak = (number(bucket, "maxCpuPercent") / max_cpu * 100.).max(2.);
                    let average = (number(bucket, "avgCpuPercent") / max_cpu * 100.).max(2.);
                    div()
                        .relative()
                        .flex_1()
                        .min_w(dp(4.))
                        .h_full()
                        .child(
                            div()
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .right_0()
                                .h(relative(peak as f32 / 100.))
                                .rounded_t(dp(2.))
                                .bg(theme.foreground.opacity(0.15)),
                        )
                        .child(
                            div()
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .right_0()
                                .h(relative(average as f32 / 100.))
                                .rounded_t(dp(2.))
                                .bg(theme.foreground.opacity(0.6)),
                        )
                })),
        );
    let shallowest = top
        .iter()
        .filter(|process| process["isServerRoot"].as_bool() != Some(true))
        .map(|process| number(process, "depth") as i64)
        .min();
    let rows: Vec<Vec<AnyElement>> = top
        .iter()
        .map(|process| {
            let root = process["isServerRoot"].as_bool() == Some(true);
            let depth = match (root, shallowest) {
                (true, _) | (_, None) => 0,
                (false, Some(min)) => (number(process, "depth") as i64 - min + 1).max(1),
            };
            let command = process["command"].as_str().unwrap_or_default().to_owned();
            vec![
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .pl(px(depth.min(6) as f32 * 10.))
                    .child(div().flex_none().size(dp(20.)))
                    .child(dot(
                        if root {
                            theme.warning.opacity(0.9)
                        } else {
                            Hsla::from(rgb(SUCCESS)).opacity(0.8)
                        },
                        6.,
                    ))
                    .child(strong(short_process_name(&command), theme))
                    .into_any_element(),
                mono(
                    cpu_time(number(process, "cpuSecondsApprox")),
                    theme.foreground,
                ),
                mono(
                    format!("{}%", cpu_percent(number(process, "currentCpuPercent"))),
                    theme.foreground,
                ),
                mono(
                    format!("{}%", cpu_percent(number(process, "avgCpuPercent"))),
                    theme.foreground,
                ),
                mono(
                    format!("{}%", cpu_percent(number(process, "maxCpuPercent"))),
                    theme.foreground,
                ),
                mono(bytes(number(process, "maxRssBytes")), theme.foreground),
                div()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(command)
                    .into_any_element(),
                mono(
                    (number(process, "pid") as i64).to_string(),
                    theme.muted_foreground,
                ),
            ]
        })
        .collect();
    let body = div()
        .flex()
        .flex_col()
        .child(stats)
        .children(errors(messages, theme))
        .child(chart)
        .child(
            div()
                .border_t_1()
                .border_color(hairline(theme, 0.6))
                .child(table(
                    "history-table",
                    &[
                        col(t("Process"), 0.24, false),
                        col(t("CPU Time"), 0.10, true),
                        col(
                            crate::i18n::meaning(0x4842_a70a_611c_de2a, "Current"),
                            0.10,
                            true,
                        ),
                        col(t("Average"), 0.10, true),
                        col(t("Peak"), 0.10, true),
                        col(t("Max Mem"), 0.10, true),
                        col(t("Command"), 0.16, false),
                        col(t("PID"), 0.10, true),
                    ],
                    rows,
                    if loading {
                        t("Collecting process resource samples...")
                    } else {
                        t("No process resource samples found for this window.")
                    },
                    980.,
                    11.,
                    true,
                    16.,
                    theme,
                )),
        )
        .into_any_element();
    section(
        "resource-history",
        None,
        t("Resource History"),
        Some(action),
        body,
        theme,
    )
}

fn trace_sections(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let load = view.loaded("trace-diagnostics");
    let data = match load {
        Some(Load::Ready(value)) => Some(value.clone()),
        _ => None,
    };
    let failure = match load {
        Some(Load::Failed(error)) => Some(error.clone()),
        _ => None,
    };
    let loading = matches!(load, Some(Load::Loading) | None);
    let logs = view.session.read(cx).server_config["observability"]["logsDirectoryPath"]
        .as_str()
        .map(str::to_owned);
    let hover = theme.accent;
    let folder = div()
        .id("trace-open-logs")
        .flex()
        .flex_none()
        .size(dp(24.))
        .items_center()
        .justify_center()
        .rounded(dp(6.))
        .when(logs.is_none(), |button| button.opacity(0.64))
        .when(logs.is_some(), |button| {
            button.cursor_pointer().hover(move |style| style.bg(hover))
        })
        .child(icon("folder-open", dp(14.), theme.muted_foreground))
        .on_click(cx.listener(move |_, _, _, cx| {
            if let Some(path) = &logs {
                cx.open_with_system(std::path::Path::new(path));
            }
        }));
    let action = div()
        .flex()
        .items_center()
        .gap(dp(6.))
        .child(last_checked(read_at(load), theme))
        .child(folder)
        .child(refresh_button(
            "trace-refresh",
            24.,
            theme,
            cx,
            |this, cx| {
                reload(this, "trace-diagnostics", cx);
            },
        ))
        .into_any_element();
    let empty = Value::Null;
    let snap = data.as_ref().unwrap_or(&empty);
    let has = data.is_some();
    let count = |key: &str| (number(snap, key) as i64).to_string();
    let shown = |text: String| if has { text } else { "...".to_owned() };
    let failures = number(snap, "failureCount");
    let slow = number(snap, "slowSpanCount");
    let parse_errors = number(snap, "parseErrorCount");
    let stats = stats_grid(
        vec![
            (t("Spans"), shown(count("recordCount")), false, None),
            (
                t("Failures"),
                shown(count("failureCount")),
                false,
                (failures > 0.).then_some(theme.destructive),
            ),
            (
                t("Slow Spans"),
                shown(count("slowSpanCount")),
                true,
                (slow > 0.).then_some(theme.warning_foreground),
            ),
            (
                t("Parse Errors"),
                shown(count("parseErrorCount")),
                false,
                (parse_errors > 0.).then_some(theme.warning_foreground),
            ),
        ],
        theme,
    );
    let mut messages = Vec::new();
    if let Some(error) = some(&snap["error"]).and_then(|error| error["message"].as_str()) {
        let partial = some(&snap["partialFailure"]).and_then(Value::as_bool) == Some(true);
        messages.push(if partial {
            (
                tr!("Some trace files could not be read, so diagnostics may be incomplete. {message}", message = error),
                theme.warning_foreground,
            )
        } else {
            (error.to_owned(), theme.destructive)
        });
    }
    if let Some(error) = failure {
        messages.push((error, theme.destructive));
    }
    let trace_body = div()
        .flex()
        .flex_col()
        .child(stats)
        .children(errors(messages, theme))
        .into_any_element();
    let now = crate::time::now();
    let ago = |value: &Value| crate::time::relative_ago(value.as_str().unwrap_or_default(), now);
    let list = |key: &str| snap[key].as_array().cloned().unwrap_or_default();
    let empty_rows = |label: &str| {
        div()
            .px_5()
            .py_4()
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(label.to_owned())
            .into_any_element()
    };
    let span_cell = |text: &Value| {
        div()
            .min_w_0()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(text.as_str().unwrap_or_default().to_owned())
            .into_any_element()
    };
    let trace_id = |value: &Value| {
        let id = value.as_str().unwrap_or_default();
        let short = if id.chars().count() > 16 {
            format!("{}…{}", &id[..8], &id[id.len() - 8..])
        } else {
            id.to_owned()
        };
        div()
            .truncate()
            .font_family(mono_font())
            .text_color(theme.muted_foreground)
            .child(short)
            .into_any_element()
    };
    let latest = list("latestFailures");
    let latest_body = if latest.is_empty() {
        empty_rows(if loading {
            t("Loading failures...")
        } else {
            t("No failed spans found.")
        })
    } else {
        table(
            "latest-failures",
            &[
                col(t("Span"), 0.3, false),
                col(t("Cause"), 0.4, false),
                col(t("Duration"), 0.15, false),
                col(t("Ended"), 0.15, false),
            ],
            latest
                .iter()
                .map(|failure| {
                    vec![
                        span_cell(&failure["name"]),
                        plain(
                            failure["cause"].as_str().unwrap_or_default().to_owned(),
                            theme.muted_foreground,
                        ),
                        mono(
                            diagnostics_duration(number(failure, "durationMs")),
                            theme.foreground,
                        ),
                        mono(ago(&failure["endedAt"]), theme.muted_foreground),
                    ]
                })
                .collect(),
            "",
            640.,
            11.,
            false,
            16.,
            theme,
        )
    };
    let common = list("commonFailures");
    let common_body = if common.is_empty() {
        empty_rows(if loading {
            t("Loading failure groups...")
        } else {
            t("No repeated failures found.")
        })
    } else {
        table(
            "common-failures",
            &[
                col(t("Span"), 0.3, false),
                col(t("Count"), 0.12, false),
                col(t("Cause"), 0.43, false),
                col(t("Last Seen"), 0.15, false),
            ],
            common
                .iter()
                .map(|failure| {
                    vec![
                        span_cell(&failure["name"]),
                        mono(
                            (number(failure, "count") as i64).to_string(),
                            theme.foreground,
                        ),
                        plain(
                            failure["cause"].as_str().unwrap_or_default().to_owned(),
                            theme.muted_foreground,
                        ),
                        mono(ago(&failure["lastSeenAt"]), theme.muted_foreground),
                    ]
                })
                .collect(),
            "",
            760.,
            11.,
            false,
            16.,
            theme,
        )
    };
    let slowest = list("slowestSpans");
    let slowest_body = if slowest.is_empty() {
        empty_rows(if loading {
            t("Loading slow spans...")
        } else {
            t("No spans found.")
        })
    } else {
        table(
            "slowest-spans",
            &[
                col(t("Span"), 0.44, false),
                col(t("Duration"), 0.14, false),
                col(t("Ended"), 0.12, false),
                col(t("Trace"), 0.30, false),
            ],
            slowest
                .iter()
                .map(|span| {
                    vec![
                        span_cell(&span["name"]),
                        mono(
                            diagnostics_duration(number(span, "durationMs")),
                            theme.foreground,
                        ),
                        mono(ago(&span["endedAt"]), theme.muted_foreground),
                        trace_id(&span["traceId"]),
                    ]
                })
                .collect(),
            "",
            900.,
            11.,
            false,
            16.,
            theme,
        )
    };
    let span_logs = list("latestWarningAndErrorLogs");
    let logs_body = if span_logs.is_empty() {
        empty_rows(if loading {
            t("Loading recent logs...")
        } else {
            t("No warnings or errors found.")
        })
    } else {
        table(
            "span-logs",
            &[
                col(t("Time"), 0.11, false),
                col(t("Level"), 0.09, false),
                col(t("Span"), 0.24, false),
                col(t("Message"), 0.26, false),
                col(t("Trace"), 0.30, false),
            ],
            span_logs
                .iter()
                .map(|event| {
                    vec![
                        mono(ago(&event["seenAt"]), theme.muted_foreground),
                        div()
                            .px(dp(6.))
                            .py(dp(2.))
                            .rounded(dp(4.))
                            .bg(theme.muted)
                            .font_family(mono_font())
                            .text_size(dp(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground.opacity(0.8))
                            .child(event["level"].as_str().unwrap_or_default().to_uppercase())
                            .into_any_element(),
                        strong(
                            event["spanName"].as_str().unwrap_or_default().to_owned(),
                            theme,
                        ),
                        div()
                            .min_w_0()
                            .line_clamp(2)
                            .text_ellipsis()
                            .text_color(theme.muted_foreground)
                            .child(event["message"].as_str().unwrap_or_default().to_owned())
                            .into_any_element(),
                        trace_id(&event["traceId"]),
                    ]
                })
                .collect(),
            "",
            920.,
            11.,
            false,
            16.,
            theme,
        )
    };
    let top = list("topSpansByCount");
    let top_body = if top.is_empty() {
        empty_rows(if loading {
            t("Loading span names...")
        } else {
            t("No spans found.")
        })
    } else {
        table(
            "top-spans",
            &[
                col(t("Span"), 0.48, false),
                col(t("Count"), 0.13, false),
                col(t("Failures"), 0.13, false),
                col(t("Average"), 0.13, false),
                col(t("Max"), 0.13, false),
            ],
            top.iter()
                .map(|span| {
                    vec![
                        span_cell(&span["name"]),
                        mono((number(span, "count") as i64).to_string(), theme.foreground),
                        mono(
                            (number(span, "failureCount") as i64).to_string(),
                            theme.foreground,
                        ),
                        mono(
                            diagnostics_duration(number(span, "averageDurationMs")),
                            theme.foreground,
                        ),
                        mono(
                            diagnostics_duration(number(span, "maxDurationMs")),
                            theme.foreground,
                        ),
                    ]
                })
                .collect(),
            "",
            760.,
            11.,
            false,
            16.,
            theme,
        )
    };
    vec![
        section(
            "trace-diagnostics",
            None,
            t("Trace Diagnostics"),
            Some(action),
            trace_body,
            theme,
        ),
        section(
            "latest-failures",
            None,
            t("Latest Failures"),
            None,
            latest_body,
            theme,
        ),
        section(
            "common-failures",
            None,
            t("Most Common Failures"),
            None,
            common_body,
            theme,
        ),
        section(
            "slowest-spans",
            None,
            t("Slowest Spans"),
            None,
            slowest_body,
            theme,
        ),
        section("span-logs", None, t("Span Logs"), None, logs_body, theme),
        section(
            "top-span-names",
            None,
            t("Top Span Names"),
            None,
            top_body,
            theme,
        ),
    ]
}

/// `SIGNALS` in `TelemetryExportSettings`.
const OTLP_SIGNALS: [(&str, &str, &str, &str, &str); 3] = [
    (
        "otlpTracesUrl",
        "otlpTracesSource",
        "otlpTracesVariable",
        "Traces endpoint",
        "traces",
    ),
    (
        "otlpMetricsUrl",
        "otlpMetricsSource",
        "otlpMetricsVariable",
        "Metrics endpoint",
        "metrics",
    ),
    (
        "otlpLogsUrl",
        "otlpLogsSource",
        "otlpLogsVariable",
        "Logs endpoint",
        "logs",
    ),
];

/// `TelemetryExportSettings`: a scope notice across environments, the OTLP form on one.
fn telemetry_export(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    if view.scope.is_none() {
        let hover = theme.accent;
        let environments = (view.host.read(cx).listed_machines().iter())
            .map(|machine| {
                let key = machine.key;
                div()
                    .id(SharedString::from(format!("telemetry-export-{key}")))
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_h(dp(44.))
                    .px_4()
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .child(icon(machine.icon(), dp(16.), theme.muted_foreground))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(machine.saved.label.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .children(machine.address()),
                    )
                    .child(icon("chevron-right", dp(16.), theme.muted_foreground))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_scope(Some(key), cx)))
                    .into_any_element()
            })
            .collect();
        let body = div()
            .py_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .px(dp(30.))
                    .pt_2()
                    .pb_8()
                    .child(view.scope_sentence(theme, window, cx))
                    .child(
                        div()
                            .mt_8()
                            .mb_3()
                            .px_4()
                            .text_sm()
                            .line_height(dp(20.))
                            .text_color(theme.muted_foreground)
                            .child(t(
                                "Choose one environment to configure its telemetry exports.",
                            )),
                    )
                    .child(widgets::group(environments, theme)),
            )
            .into_any_element();
        return section(
            "telemetry-export",
            None,
            t("OpenTelemetry export"),
            None,
            body,
            theme,
        );
    }

    let (saved, running) = {
        let session = view.session.read(cx);
        (
            session.server_settings["observability"].clone(),
            session.server_config["observability"].clone(),
        )
    };
    let saving = view.scratch.contains_key("otlp-saving");
    let message = view
        .scratch
        .get("otlp-message")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let can_check =
        view.session.read(cx).server_config["environment"]["capabilities"]["otlpEndpointCheck"]
            .as_bool()
            == Some(true);
    let mut rows = Vec::new();
    let mut changed = false;
    for (key, source_key, variable_key, label, signal) in OTLP_SIGNALS {
        let label = t(label);
        let id = format!("otlp-{key}");
        let saved_url = saved[key].as_str().unwrap_or_default().to_owned();
        let placeholder = format!("http://localhost:4318/v1/{signal}");
        // `bare_text_field` first: it only subscribes to an input it creates.
        let input =
            view.bare_text_field(&id, &saved_url, &placeholder, window, cx, |this, _, cx| {
                this.scratch.remove("otlp-message");
                cx.notify();
            });
        let value = view
            .inputs
            .get(&id)
            .map(|input| input.read(cx).value().trim().to_owned())
            .unwrap_or_default();
        changed |= value != saved_url;
        let override_label = match running[source_key].as_str() {
            Some("environment") if running[key].is_string() => Some(t("Set by environment")),
            Some("bootstrap") if running[key].is_string() => Some(t("Set by desktop")),
            _ => None,
        };
        let running_url = running[key].as_str().unwrap_or_default().to_owned();
        let variable = override_label
            .and(running[variable_key].as_str())
            .map(str::to_owned);
        let url = if override_label.is_some() {
            running_url.clone()
        } else {
            value.clone()
        };
        let http = url.len() > 7
            && (url.to_ascii_lowercase().starts_with("http://")
                || url.to_ascii_lowercase().starts_with("https://"));
        let check = view.scratch.get(&format!("otlp-check-{key}")).cloned();
        let checking = check
            .as_ref()
            .is_some_and(|check| check["url"] == json!(url) && check["result"].is_null());
        let gray = muted(theme, 0.4);
        // `endpointStatus`.
        let status: Option<(String, Hsla)> = can_check.then(|| {
            if url.is_empty() {
                return (
                    crate::i18n::meaning(0xaf08_2143_2672_6066, "Off").to_owned(),
                    gray,
                );
            }
            let Some(check) = check.as_ref().filter(|check| check["url"] == json!(url)) else {
                return (t("Not checked").to_owned(), gray);
            };
            let result = &check["result"];
            match result["_tag"].as_str() {
                None => (t("Checking…").to_owned(), theme.warning),
                Some("Accepted") => (
                    tr!(
                        "Connected · {ms} ms",
                        ms = number(result, "latencyMs").round() as i64
                    ),
                    rgb(SUCCESS).into(),
                ),
                Some("Rejected") => (
                    tr!(
                        "Rejected · HTTP {status}",
                        status = number(result, "status") as i64
                    ),
                    theme.destructive,
                ),
                _ => (
                    if result["timedOut"].as_bool() == Some(true) {
                        t("Timed out")
                    } else {
                        t("Unreachable")
                    }
                    .to_owned(),
                    theme.destructive,
                ),
            }
        });
        let status = match (override_label, status) {
            (Some(text), Some((check, dot))) => Some((format!("{text} · {check}"), dot)),
            (Some(text), None) => Some((text.to_owned(), gray)),
            (None, status) => status,
        };
        let test_enabled = http && !checking;
        let test = can_check.then(|| {
            let url = url.clone();
            widgets::outline_button(
                SharedString::from(format!("otlp-test-{key}")),
                None,
                crate::i18n::meaning(0xf7c3_ae7a_79ed_e728, "Test"),
                false,
                theme,
            )
            .when(!test_enabled, |button| button.opacity(0.64))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !test_enabled {
                    return;
                }
                let check_key = format!("otlp-check-{key}");
                this.scratch
                    .insert(check_key.clone(), json!({ "url": url, "result": null }));
                let view = cx.entity().downgrade();
                let url = url.clone();
                this.session.update(cx, |session, cx| {
                    session.rpc(
                        "server.checkOtlpEndpoint",
                        json!({ "signal": signal, "url": url }),
                        cx,
                        move |_, result, cx| {
                            let _ = view.update(cx, |this, cx| {
                                // A newer attempt owns the slot.
                                let current = this.scratch.get(&check_key).is_some_and(|check| {
                                    check["url"] == json!(url) && check["result"].is_null()
                                });
                                if current {
                                    match result {
                                        Ok(value) => {
                                            this.scratch.insert(
                                                check_key,
                                                json!({ "url": url, "result": value }),
                                            );
                                        }
                                        Err(_) => {
                                            this.scratch.remove(&check_key);
                                        }
                                    }
                                }
                                cx.notify();
                            });
                        },
                    );
                });
                cx.notify();
            }))
        });
        rows.push(
            div()
                .flex()
                .flex_col()
                .gap(dp(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(dp(6.))
                                .children(status.as_ref().map(|(_, color)| {
                                    div()
                                        .flex()
                                        .size(dp(12.))
                                        .items_center()
                                        .justify_center()
                                        .child(dot(*color, 8.))
                                }))
                                // `Label` is `text-sm/4`.
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(dp(16.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(label),
                                ),
                        )
                        .children(status.map(|(text, _)| {
                            div()
                                .text_xs()
                                .line_height(dp(16.))
                                .text_color(theme.muted_foreground)
                                .child(text)
                        })),
                )
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            widgets::field(theme, None)
                                .flex_1()
                                .min_w_0()
                                .child(div().flex_1().min_w_0().child(input)),
                        )
                        .children(test),
                )
                .children((saved_url != running_url || variable.is_some()).then(|| {
                    let running_text = if running_url.is_empty() {
                        t("Disabled").to_owned()
                    } else {
                        running_url.clone()
                    };
                    div()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(match &variable {
                            Some(variable) => {
                                tr!("Running: {} from {}", _ = running_text, _ = variable)
                            }
                            None => tr!("Running: {url}", url = running_text),
                        })
                }))
                .into_any_element(),
        );
    }
    let enabled = changed && !saving;
    let discard = widgets::outline_button("otlp-discard", None, t("Discard"), true, theme)
        .when(!enabled, |button| button.opacity(0.64))
        .on_click(cx.listener(move |this, _, _, cx| {
            if !enabled {
                return;
            }
            for (key, ..) in OTLP_SIGNALS {
                this.inputs.remove(&format!("otlp-{key}"));
            }
            this.scratch.remove("otlp-message");
            cx.notify();
        }));
    let primary = theme.primary;
    let save = div()
        .id("otlp-save")
        .flex()
        .items_center()
        .h(dp(24.))
        .px_2()
        .rounded(dp(6.))
        .bg(primary)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.primary_foreground)
        .when(!enabled, |button| button.opacity(0.64))
        .when(enabled, Styled::cursor_pointer)
        .child(if saving { t("Saving…") } else { t("Save") })
        .on_click(cx.listener(move |this, _, _, cx| {
            if this.scratch.contains_key("otlp-saving") {
                return;
            }
            let saved = this.session.read(cx).server_settings["observability"].clone();
            let mut observability = if saved.is_object() {
                saved.clone()
            } else {
                json!({})
            };
            // Re-read the inputs here: typing does not re-render the page, so `enabled` may lag.
            let mut any = false;
            for (key, ..) in OTLP_SIGNALS {
                if let Some(input) = this.inputs.get(&format!("otlp-{key}")) {
                    let value = input.read(cx).value().trim().to_owned();
                    any |= value != saved[key].as_str().unwrap_or_default();
                    observability[key] = json!(value);
                }
            }
            if !any {
                return;
            }
            this.scratch.insert("otlp-saving".into(), json!(true));
            let view = cx.entity().downgrade();
            this.session.update(cx, |session, cx| {
                session.rpc(
                    "server.updateSettings",
                    json!({ "patch": { "observability": observability.clone() } }),
                    cx,
                    move |session, result, cx| {
                        if result.is_ok() {
                            session.server_settings["observability"] = observability;
                        }
                        let _ = view.update(cx, |this, cx| {
                            this.scratch.remove("otlp-saving");
                            match result {
                                Ok(_) => {
                                    this.scratch.insert(
                                        "otlp-message".into(),
                                        json!("Saved. Restart the server to apply."),
                                    );
                                }
                                Err(error) => crate::toast::show(
                                    crate::toast::Toast::new(
                                        crate::toast::Kind::Error,
                                        t("Setting not saved"),
                                    )
                                    .description(error),
                                    cx,
                                ),
                            }
                            cx.notify();
                        });
                    },
                );
            });
            cx.notify();
        }));
    let body = div()
        .flex()
        .flex_col()
        .gap_4()
        .px_5()
        .py_4()
        .child(
            div()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(t("Send traces, metrics, and logs to an OTLP HTTP receiver. Restart the server to apply. Environment variables override these settings.")),
        )
        .children(rows)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .children(message),
                )
                .child(div().flex().flex_none().gap_2().child(discard).child(save)),
        )
        .into_any_element();
    section(
        "telemetry-export",
        None,
        t("OpenTelemetry export"),
        None,
        body,
        theme,
    )
}
