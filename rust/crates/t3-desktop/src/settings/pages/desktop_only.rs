//! Pages whose settings drive desktop-shell features (window capture, the in-app browser, its
//! recordings). The web app outside Electron shows them inert under "Only available in the
//! desktop app."; this client has none of those features yet, so it shows the same.

use gpui_kit::{AnyElement, Context, IntoElement, ParentElement, Styled, Window, div};
use serde_json::Value;

use super::{choices, unavailable};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{SettingsView, page_section, title};
use crate::theme::Theme;

const DESKTOP_ONLY: &str = "Only available in the desktop app.";

fn inert_switch(id: &str, checked: bool, theme: &Theme) -> AnyElement {
    widgets::switch(
        gpui_kit::SharedString::from(format!("{id}-switch")),
        checked,
        true,
        theme,
    )
    .into_any_element()
}

fn inert_select(label: &str, width: f32, theme: &Theme) -> AnyElement {
    div()
        .opacity(0.64)
        .child(widgets::select_trigger(
            gpui_kit::SharedString::from(format!("inert-{label}")),
            None,
            label.to_owned(),
            width,
            theme,
        ))
        .into_any_element()
}

/// `SnapShotSettings` in a browser.
pub fn snap_shot(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let enabled = view.bool("snapShotEnabled", cx);
    vec![page_section(
        "snap-shot",
        t("SnapShots"),
        vec![unavailable(
            t(DESKTOP_ONLY),
            vec![
                Row::new(title("snap-shot-enabled"))
                    .description(t("Capture a window and attach it to your current draft."))
                    .control(inert_switch("snap-shot-enabled", enabled, theme))
                    .disabled(true)
                    .render(theme),
            ],
            theme,
        )],
        theme,
    )]
}

/// `BrowserSettingsPanel` (`IntegrationsSettings.tsx`) in a browser.
pub fn browser(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let agent_access = vec![view.switch_row(
        "agent-browser-access",
        if view.in_project() {
            t("Allow agents in this project to use the shared browser. Applies when the agent session next starts.")
        } else {
            t("Allow agents to use the shared browser. Projects can override it.")
        },
        "enableAgentBrowserAccess",
        theme,
        cx,
    )];
    let profiles = Row::new(title("browser-profiles"))
        .description(t(
            "Profiles separate cookies and logins. Incognito data is cleared when the app closes.",
        ))
        .control(
            widgets::outline_button(
                "browser-add-profile",
                Some("plus"),
                t("Add profile"),
                false,
                theme,
            )
            .opacity(0.64),
        )
        .children(
            div().pt_2().pb_2().child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(dp(42.))
                    .px_3()
                    .rounded(dp(8.))
                    .border_1()
                    .border_color(widgets::fade(theme.border, 0.6))
                    .child(
                        div()
                            .text_sm()
                            .opacity(0.64)
                            .text_color(theme.foreground)
                            .child(t("Default")),
                    )
                    .child(
                        widgets::badge(
                            crate::i18n::meaning(0x45c5_8c29_0029_a7fc, "Default"),
                            theme.primary_foreground,
                            theme.primary,
                        )
                        .h(dp(18.))
                        .text_xs()
                        .line_height(dp(16.))
                        .opacity(0.64),
                    )
                    .child(div().flex_1())
                    .child(
                        crate::ui::icon("ellipsis-vertical", dp(16.), theme.muted_foreground)
                            .opacity(0.64),
                    ),
            ),
        )
        .disabled(true)
        .render(theme);
    let link_target = Row::new(title("browser-link-target"))
        .description(
            t("Where links in the chat and terminal open. Hold ⌘ or Ctrl while clicking a link to open it in your default browser either way."),
        )
        .control(inert_select(t("Your default browser"), 160., theme))
        .disabled(true)
        .render(theme);
    let auto_show = view.bool("browserAutoShowFloatingPreview", cx);
    let floating = Row::new(title("browser-auto-show-floating-preview"))
        .description(
            t("Show the floating preview when an agent opens a browser or device unless the agent says otherwise, and when you close the right panel."),
        )
        .reset(crate::settings::lock::only_locked(
            view.lock("browserAutoShowFloatingPreview", cx),
        ))
        .control(view.switch(
            "browser-auto-show",
            auto_show,
            move |this, cx| {
                this.update(
                    vec![("browserAutoShowFloatingPreview", Value::Bool(!auto_show))],
                    cx,
                );
            },
            theme,
            cx,
        ))
        .render(theme);
    let viewport = view.value("browserDefaultViewport", cx);
    let zoom = view
        .value("browserDefaultZoomFactor", cx)
        .as_f64()
        .unwrap_or(1.);
    let appearance = match view.str("browserDefaultAppearance", cx).as_str() {
        "light" => crate::i18n::meaning(0xa5e2_0701_f9d2_dcdd, "Light"),
        "dark" => crate::i18n::meaning(0xaf21_5abf_c06b_0968, "Dark"),
        _ => crate::i18n::meaning(0x8001_5361_e96c_9fa9, "System"),
    };
    let advanced = vec![unavailable(
        t(DESKTOP_ONLY),
        vec![
            Row::new(title("browser-default-viewport"))
                .description(
                    t("Tab size for you and agents. Fill fits the panel; other sizes show the device toolbar."),
                )
                .control(inert_select(
                    if viewport["_tag"] == "fill" { "Fill" } else { crate::i18n::meaning(0x3513_55c7_f622_7ad5, "Custom") },
                    160.,
                    theme,
                ))
                .disabled(true)
                .render(theme),
            Row::new(title("browser-default-zoom"))
                .description(t("Page zoom applied to new browser tabs."))
                .control(inert_select(&format!("{}%", (zoom * 100.).round()), 160., theme))
                .disabled(true)
                .render(theme),
            Row::new(title("browser-default-appearance"))
                .description(
                    t("The color scheme pages are told to prefer. System follows your OS setting."),
                )
                .control(inert_select(appearance, 160., theme))
                .disabled(true)
                .render(theme),
        ],
        theme,
    )];
    let browsing = vec![
        unavailable(
            t(DESKTOP_ONLY),
            vec![profiles, link_target, floating],
            theme,
        ),
        view.select_row(
            "browser-search-engine",
            t("What the address bar searches when you type something that isn't a URL."),
            "browserSearchEngine",
            choices(&[
                ("duckduckgo", "DuckDuckGo"),
                ("google", "Google"),
                ("bing", "Bing"),
                ("brave", "Brave Search"),
                ("kagi", "Kagi"),
                ("ecosia", "Ecosia"),
                (
                    "custom",
                    crate::i18n::meaning(0x3513_55c7_f622_7ad5, "Custom"),
                ),
            ]),
            160.,
            theme,
            cx,
        ),
        view.advanced("browser", advanced, theme, cx),
    ];
    let frame_rate = view.value("browserRecordingFrameRate", cx);
    let keys = view.bool("browserRecordingShowKeyPresses", cx);
    let mouse = view.bool("browserRecordingShowMousePresses", cx);
    let recordings = vec![unavailable(
        t(DESKTOP_ONLY),
        vec![
            Row::new(title("browser-recording-frame-rate"))
                .description(
                    t("Maximum recording rate. 30 fps saves CPU and storage; 60 fps is smoother."),
                )
                .control(inert_select(
                    &format!("{} fps", frame_rate.as_i64().unwrap_or(30)),
                    160.,
                    theme,
                ))
                .disabled(true)
                .render(theme),
            Row::new(title("browser-recording-key-presses"))
                .description(
                    t("Show pressed keys and shortcuts in new recordings. Password fields are excluded."),
                )
                .control(inert_switch("browser-recording-keys", keys, theme))
                .disabled(true)
                .render(theme),
            Row::new(title("browser-recording-mouse-presses"))
                .description(t("Highlight mouse presses and held buttons in new recordings."))
                .control(inert_switch("browser-recording-mouse", mouse, theme))
                .disabled(true)
                .render(theme),
        ],
        theme,
    )];
    vec![
        page_section(
            "browser-agent-access",
            t("Agent access"),
            agent_access,
            theme,
        ),
        page_section("browser", t("Browsing"), browsing, theme),
        page_section("browser-recordings", t("Recordings"), recordings, theme),
    ]
}
