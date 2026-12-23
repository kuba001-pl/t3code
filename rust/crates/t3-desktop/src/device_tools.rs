//! `DeviceToolsPanel.tsx`: the Device tools column beside (or over) the device screen, and the
//! accessibility frames its "Overlay element frames" switch polls (`deviceAxElementsAtom`).

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext, Context, ElementId, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    Window, deferred, div, px,
};
use serde_json::{Value, json};

use super::{Device, DevicePanel, TEXT_SIZES};
use crate::bridge;
use crate::device_stream;
use crate::prefs::dp;
use crate::settings::widgets::{
    fade, field_bg, ghost_button, menu_item, outline_button, shadow_xs,
};
use crate::theme::{Theme, radius};
use crate::ui::icon;

const COLOR_FILTERS: [(&str, &str); 5] = [
    ("none", "None"),
    ("grayscale", "Grayscale"),
    ("red-green", "Red / green (protanopia)"),
    ("green-red", "Green / red (deuteranopia)"),
    ("blue-yellow", "Blue / yellow (tritanopia)"),
];

const ORIENTATIONS: [(&str, &str); 4] = [
    ("portrait", "Portrait"),
    ("landscape_left", "Landscape left"),
    ("portrait_upside_down", "Upside down"),
    ("landscape_right", "Landscape right"),
];

const IOS_PERMISSIONS: [(&str, &str); 11] = [
    ("camera", "Camera"),
    ("microphone", "Microphone"),
    ("photos", "Photos"),
    ("contacts", "Contacts"),
    ("calendar", "Calendar"),
    ("reminders", "Reminders"),
    ("location", "Location"),
    ("notifications", "Notifications"),
    ("motion", "Motion"),
    ("media-library", "Media library"),
    ("faceid", "Face ID"),
];

const ANDROID_PERMISSIONS: [(&str, &str); 8] = [
    ("camera", "Camera"),
    ("microphone", "Microphone"),
    ("photos", "Photos"),
    ("contacts", "Contacts"),
    ("calendar", "Calendar"),
    ("location", "Location"),
    ("notifications", "Notifications"),
    ("motion", "Physical activity"),
];

const LOCATION_PRESETS: [(&str, f64, f64); 5] = [
    ("San Francisco", 37.7749, -122.4194),
    ("New York", 40.7128, -74.006),
    ("London", 51.5074, -0.1278),
    ("Stockholm", 59.3293, 18.0686),
    ("Tokyo", 35.6762, 139.6503),
];

const AX_POLL: Duration = Duration::from_secs(2);
const AX_ELEMENT_LIMIT: usize = 500;

/// One accessibility frame, normalized to the displayed screen (0..1 on both axes).
#[derive(Clone, Debug, PartialEq)]
pub struct AxElement {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    TextSize,
    ColorFilter,
    Orientation,
    Preset,
    Permission,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Url,
    Launch,
    Push,
    Latitude,
    Longitude,
    AppId,
}

struct Inputs {
    platform: String,
    url: Entity<InputState>,
    launch: Entity<InputState>,
    push: Entity<InputState>,
    latitude: Entity<InputState>,
    longitude: Entity<InputState>,
    app_id: Entity<InputState>,
}

impl Inputs {
    fn get(&self, field: Field) -> &Entity<InputState> {
        match field {
            Field::Url => &self.url,
            Field::Launch => &self.launch,
            Field::Push => &self.push,
            Field::Latitude => &self.latitude,
            Field::Longitude => &self.longitude,
            Field::AppId => &self.app_id,
        }
    }
}

/// The tools panel's own state (its fields, open select and folded event log).
pub struct ToolsState {
    inputs: Option<Inputs>,
    choice: Option<Choice>,
    /// The select a press outside just closed, so its own trigger does not reopen it.
    closed: Option<(Choice, Instant)>,
    permission: &'static str,
    /// The App ID field's placeholder: the app in front, which it then means.
    app_hint: String,
    event_log: bool,
    /// Fields a successful action empties on the next render (`setValue("")`).
    clear: Vec<Field>,
    /// The fields the running action empties if it succeeds.
    submitted: Vec<Field>,
    /// A picked location preset, written to the fields on the next render.
    preset: Option<(f64, f64)>,
    scroll: ScrollHandle,
}

impl Default for ToolsState {
    fn default() -> Self {
        Self {
            inputs: None,
            choice: None,
            closed: None,
            permission: "camera",
            app_hint: "App ID".into(),
            event_log: false,
            clear: Vec::new(),
            submitted: Vec::new(),
            preset: None,
            scroll: ScrollHandle::new(),
        }
    }
}

impl DevicePanel {
    /// Makes the fields for the shown device's platform and empties those an action consumed.
    pub(super) fn prepare_tools(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tools_open {
            return;
        }
        let Some(device) = self.active_device(cx) else {
            return;
        };
        if self
            .tools
            .inputs
            .as_ref()
            .is_none_or(|inputs| inputs.platform != device.platform)
        {
            let ios = device.platform == "ios";
            let mut make = |placeholder: &str| {
                let placeholder = placeholder.to_owned();
                cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
            };
            self.tools.app_hint = "App ID".into();
            self.tools.inputs = Some(Inputs {
                platform: device.platform.clone(),
                url: make("https://… or myapp://"),
                launch: make(if ios {
                    "Bundle ID to launch"
                } else {
                    "Package name to launch"
                }),
                push: make("Alert text"),
                latitude: make("Latitude"),
                longitude: make("Longitude"),
                app_id: make("App ID"),
            });
        }
        let front = self
            .detail
            .as_ref()
            .and_then(|(_, detail)| detail["foregroundApp"]["id"].as_str())
            .unwrap_or("App ID")
            .to_owned();
        if let Some(inputs) = &self.tools.inputs
            && self.tools.app_hint != front
        {
            inputs.app_id.update(cx, |input, cx| {
                input.set_placeholder(front.clone(), window, cx);
            });
            self.tools.app_hint = front;
        }
        let clear = std::mem::take(&mut self.tools.clear);
        if let Some(inputs) = &self.tools.inputs {
            for field in clear {
                inputs
                    .get(field)
                    .update(cx, |input, cx| input.set_value("", window, cx));
            }
            if let Some((latitude, longitude)) = self.tools.preset.take() {
                for (field, value) in [(Field::Latitude, latitude), (Field::Longitude, longitude)] {
                    inputs.get(field).update(cx, |input, cx| {
                        input.set_value(value.to_string(), window, cx);
                    });
                }
            }
        }
    }

    fn value(&self, field: Field, cx: &gpui_kit::App) -> String {
        self.tools
            .inputs
            .as_ref()
            .map(|inputs| inputs.get(field).read(cx).value().trim().to_owned())
            .unwrap_or_default()
    }

    /// `act` for a submitted field: emptied once the action succeeds.
    fn act_clearing(&mut self, body: Value, fields: Vec<Field>, cx: &mut Context<Self>) {
        if self.acting {
            return;
        }
        self.tools.submitted = fields;
        self.act(body, cx);
    }

    /// Called when `act` settles.
    pub(super) fn action_settled(&mut self, ok: bool) {
        let fields = std::mem::take(&mut self.tools.submitted);
        if ok {
            self.tools.clear.extend(fields);
        }
    }

    fn set_ax_overlay(&mut self, on: bool, cx: &mut Context<Self>) {
        self.ax_overlay = on;
        self.ax_elements = Rc::new(Vec::new());
        self.ax_task = None;
        if on {
            self.poll_ax(cx);
        }
        self.sync_phone(cx);
        cx.notify();
    }

    /// `deviceAxElementsAtom`: every 2s while shown; a failed read keeps the last frames.
    fn poll_ax(&mut self, cx: &mut Context<Self>) {
        let Some(device) = self.active_device(cx) else {
            return;
        };
        let Some((base, token)) = self.session.read(cx).media().cloned() else {
            return;
        };
        let ios = device.platform == "ios";
        let path = if ios {
            format!(
                "{}/serve-sim/helper/{}/ax",
                device_stream::HUB,
                device_stream::url_escape(&device.id)
            )
        } else {
            format!(
                "{}/serve-emu/api/accessibility?device={}",
                device_stream::HUB,
                device_stream::url_escape(&device.id)
            )
        };
        let Ok(url) = base.join(&path) else {
            return;
        };
        self.ax_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let (url, token) = (url.clone(), token.clone());
                let read = bridge::spawn(async move {
                    let response = reqwest::Client::new()
                        .get(url)
                        .bearer_auth(token)
                        .send()
                        .await
                        .ok()?;
                    if !response.status().is_success() {
                        return None;
                    }
                    response.json::<Value>().await.ok()
                });
                let elements = read
                    .await
                    .flatten()
                    .and_then(|payload| parse_ax(ios, &payload));
                let shown = this.update(cx, |this, cx| {
                    if let Some(elements) = elements
                        && *this.ax_elements != elements
                    {
                        this.ax_elements = Rc::new(elements);
                        cx.notify();
                    }
                    this.surface
                });
                if !shown.unwrap_or(false) {
                    return;
                }
                cx.background_executor().timer(AX_POLL).await;
            }
        }));
    }

    pub(super) fn tools_panel(
        &self,
        device: &Device,
        wide: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ios = device.platform == "ios";
        let detail = self
            .detail
            .as_ref()
            .filter(|(id, _)| *id == device.id)
            .map(|(_, detail)| detail);
        let settings = detail.and_then(|d| d.get("settings"));
        let setting = |key: &str| settings.and_then(|s| s.get(key)).filter(|v| !v.is_null());
        let text = |key: &str| setting(key).and_then(Value::as_str).map(str::to_owned);
        let flag = |key: &str| setting(key).and_then(Value::as_bool);
        let foreground = detail
            .and_then(|d| d.get("foregroundApp"))
            .and_then(|app| app.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let disabled = self.acting || detail.is_none() || !self.surface;
        let error = self.workspace_error.clone();
        let diagnostics = self.host_diagnostics(device);

        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(dp(36.))
            .px(dp(12.))
            .border_b_1()
            .border_color(theme.border)
            .child(div().font_weight(FontWeight::MEDIUM).child("Tools"))
            .when(self.acting, |h| {
                h.child(icon("loader-circle", dp(14.), theme.muted_foreground))
            })
            .child(
                div()
                    .id("tools-close")
                    .ml_auto()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(dp(24.))
                    .rounded(dp(6.))
                    .cursor_pointer()
                    .hover({
                        let hover = theme.accent;
                        move |s| s.bg(hover)
                    })
                    .child(icon("x", dp(14.), theme.muted_foreground.opacity(0.8)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tools_open = false;
                        this.tools.choice = None;
                        cx.notify();
                    })),
            );

        let mut body = div()
            .id("tools-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.tools.scroll);
        if let Some(error) = &error {
            body = body.child(
                div()
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(theme.destructive.opacity(0.1))
                    .px(dp(12.))
                    .py(dp(8.))
                    .text_xs()
                    .text_color(theme.destructive)
                    .child(error.clone()),
            );
        }
        if detail.is_none() && error.is_none() {
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px(dp(12.))
                    .py(dp(12.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(icon("loader-circle", dp(14.), theme.muted_foreground))
                    .child("Reading device settings…"),
            );
        }
        if let Some(diagnostics) = diagnostics {
            body = body.child(section(
                "Host diagnostics",
                vec![
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(diagnostics)
                        .into_any_element(),
                ],
                false,
                theme,
            ));
        }

        // App
        let mut app = vec![row(
            "Foreground",
            div()
                .truncate()
                .font_family(crate::prefs::mono_font())
                .text_xs()
                .child(foreground.clone().unwrap_or_else(|| "-".into()))
                .into_any_element(),
            theme,
        )];
        if let Some(app_id) = foreground.clone() {
            let relaunch = app_id.clone();
            app.push(
                div()
                    .flex()
                    .gap(dp(6.))
                    .child(self.outline(
                        "tools-terminate",
                        "Terminate",
                        disabled,
                        theme,
                        cx,
                        move |this, cx| {
                            this.act(json!({"type": "terminateApp", "appId": app_id}), cx);
                        },
                    ))
                    .child(self.outline(
                        "tools-relaunch",
                        "Relaunch",
                        disabled,
                        theme,
                        cx,
                        move |this, cx| {
                            this.act(json!({"type": "launchApp", "appId": relaunch}), cx);
                        },
                    ))
                    .into_any_element(),
            );
        }
        app.push(self.submit_row(
            Field::Url,
            "Open",
            disabled,
            theme,
            cx,
            |url| json!({"type": "openUrl", "url": url}),
        ));
        app.push(self.submit_row(
            Field::Launch,
            "Launch",
            disabled,
            theme,
            cx,
            |id| json!({"type": "launchApp", "appId": id}),
        ));
        body = body.child(section("App", app, false, theme));

        // Simulator / Emulator
        let appearance = text("appearance");
        let mut sim = vec![row(
            "Appearance",
            div()
                .flex()
                .map(|group| segmented(group, theme))
                .child(self.toggle(
                    "tools-light",
                    "Light",
                    appearance.as_deref() == Some("light"),
                    disabled,
                    theme,
                    cx,
                    |this, cx| this.act(json!({"type": "setAppearance", "value": "light"}), cx),
                ))
                .child(self.toggle(
                    "tools-dark",
                    "Dark",
                    appearance.as_deref() == Some("dark"),
                    disabled,
                    theme,
                    cx,
                    |this, cx| this.act(json!({"type": "setAppearance", "value": "dark"}), cx),
                ))
                .into_any_element(),
            theme,
        )];
        sim.push(row(
            "Text size",
            self.choice_select(
                Choice::TextSize,
                &TEXT_SIZES,
                text("textSize").as_deref(),
                None,
                160.,
                disabled,
                theme,
                cx,
                |this, value, cx| this.act(json!({"type": "setTextSize", "value": value}), cx),
            ),
            theme,
        ));
        if ios {
            let glass = text("liquidGlass");
            let glass_disabled = disabled || glass.is_none();
            sim.push(row(
                "Liquid Glass",
                div()
                    .flex()
                    .map(|group| segmented(group, theme))
                    .child(self.toggle(
                        "tools-glass-clear",
                        "Clear",
                        glass.as_deref() == Some("clear"),
                        glass_disabled,
                        theme,
                        cx,
                        |this, cx| {
                            this.act(json!({"type": "setLiquidGlass", "value": "clear"}), cx);
                        },
                    ))
                    .child(self.toggle(
                        "tools-glass-tinted",
                        "Tinted",
                        glass.as_deref() == Some("tinted"),
                        glass_disabled,
                        theme,
                        cx,
                        |this, cx| {
                            this.act(json!({"type": "setLiquidGlass", "value": "tinted"}), cx);
                        },
                    ))
                    .into_any_element(),
                theme,
            ));
            sim.push(row(
                "Color filter",
                self.choice_select(
                    Choice::ColorFilter,
                    &COLOR_FILTERS,
                    text("colorFilter").as_deref(),
                    None,
                    160.,
                    disabled,
                    theme,
                    cx,
                    |this, value, cx| {
                        this.act(json!({"type": "setColorFilter", "value": value}), cx);
                    },
                ),
                theme,
            ));
        } else {
            sim.push(row(
                "Orientation",
                self.choice_select(
                    Choice::Orientation,
                    &ORIENTATIONS,
                    None,
                    Some("Rotate to…"),
                    160.,
                    disabled,
                    theme,
                    cx,
                    |this, value, cx| {
                        this.act(json!({"type": "setOrientation", "value": value}), cx);
                    },
                ),
                theme,
            ));
        }
        let toggles: &[(&str, &'static str)] = if ios {
            &[
                ("Reduce Motion", "reduceMotion"),
                ("Increase Contrast", "increaseContrast"),
                ("Reduce Transparency", "reduceTransparency"),
                ("Show Borders", "showBorders"),
                ("VoiceOver", "voiceOver"),
            ]
        } else {
            &[
                ("Reduce Motion", "reduceMotion"),
                ("Network", "networkEnabled"),
            ]
        };
        for (label, key) in toggles {
            let key: &'static str = key;
            sim.push(self.switch_row(
                label,
                flag(key),
                disabled,
                theme,
                cx,
                move |this, on, cx| {
                    this.act(
                        json!({"type": "setToggle", "setting": key, "value": on}),
                        cx,
                    );
                },
            ));
        }
        body = body.child(section(
            if ios { "Simulator" } else { "Emulator" },
            sim,
            false,
            theme,
        ));

        // Accessibility (the hub is always reachable through this server's proxy).
        body = body.child(section(
            "Accessibility",
            vec![self.switch_row(
                "Overlay element frames",
                Some(self.ax_overlay),
                false,
                theme,
                cx,
                DevicePanel::set_ax_overlay,
            )],
            false,
            theme,
        ));

        body = body.child(self.location_section(ios, disabled, theme, cx));
        body =
            body.child(self.permissions_section(ios, foreground.as_deref(), disabled, theme, cx));

        if ios {
            let mut push = vec![self.submit_row(
                Field::Push,
                "Send",
                disabled || foreground.is_none(),
                theme,
                cx,
                {
                    let app = foreground.clone().unwrap_or_default();
                    move |payload| json!({"type": "sendPush", "appId": app, "payload": payload})
                },
            )];
            if foreground.is_none() {
                push.push(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Open an app first.")
                        .into_any_element(),
                );
            }
            body = body.child(section("Push notification", push, false, theme));
            body = body.child(self.event_log(theme, cx));
        }

        div()
            .id("device-tools")
            .flex()
            .flex_col()
            .min_h_0()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.background)
            .text_sm()
            .when(wide, |panel| panel.w(dp(288.)).flex_none())
            .when(!wide, |panel| {
                panel
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right_0()
                    .w_full()
                    .max_w(dp(288.))
                    .shadow_lg()
                    .map(crate::ui::css_blur)
                    .occlude()
            })
            .child(header)
            .child(body)
            .into_any_element()
    }

    /// The shown device's host diagnostics (`DevicePanel`'s `diagnostics`): its status detail
    /// while the host is ready.
    fn host_diagnostics(&self, device: &Device) -> Option<String> {
        let state = self.state.as_ref()?;
        let host = state.hosts.iter().find(|h| h.id == device.host_id)?;
        let status = state.host_statuses.get(&host.id);
        let detail = status
            .and_then(|s| s.get("detail"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                (host.kind == "local")
                    .then(|| state.host_status_detail.clone())
                    .flatten()
            })?;
        let ready = status
            .and_then(|s| s.get("status"))
            .and_then(Value::as_str)
            .unwrap_or(&state.host_status)
            == "ready";
        (ready && !detail.is_empty()).then_some(detail)
    }

    fn location_section(
        &self,
        ios: bool,
        disabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let latitude = self.value(Field::Latitude, cx);
        let longitude = self.value(Field::Longitude, cx);
        let parsed = (latitude.parse::<f64>(), longitude.parse::<f64>());
        let valid = matches!(parsed, (Ok(lat), Ok(lng)) if lat.abs() <= 90. && lng.abs() <= 180.);
        let mut actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(dp(6.))
            .child(self.choice_select(
                Choice::Preset,
                &[],
                None,
                Some("Preset…"),
                144.,
                disabled,
                theme,
                cx,
                |_, _, _| {},
            ))
            .child(self.outline(
                "tools-location-set",
                "Set",
                disabled || !valid,
                theme,
                cx,
                move |this, cx| {
                    if let (Ok(latitude), Ok(longitude)) = parsed.clone() {
                        this.act(
                            json!({"type": "setLocation", "latitude": latitude, "longitude": longitude}),
                            cx,
                        );
                    }
                },
            ));
        if ios {
            actions = actions.child(self.ghost(
                "tools-location-clear",
                "Clear",
                disabled,
                theme,
                cx,
                |this, cx| {
                    this.tools.clear.extend([Field::Latitude, Field::Longitude]);
                    this.act(json!({"type": "clearLocation"}), cx);
                },
            ));
        }
        section(
            "Location",
            vec![
                div()
                    .flex()
                    .gap(dp(6.))
                    .children([Field::Latitude, Field::Longitude].map(|field| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.field(field, disabled, theme))
                    }))
                    .into_any_element(),
                actions.into_any_element(),
            ],
            false,
            theme,
        )
    }

    fn permissions_section(
        &self,
        ios: bool,
        foreground: Option<&str>,
        disabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let typed = self.value(Field::AppId, cx);
        let app_id = if typed.is_empty() {
            foreground.unwrap_or_default().to_owned()
        } else {
            typed
        };
        let permission = self.tools.permission;
        let mut decide = |id: &'static str, label: &'static str, decision: &'static str, ghost| {
            let app_id = app_id.clone();
            let off = disabled || app_id.is_empty();
            let run = move |this: &mut Self, cx: &mut Context<Self>| {
                this.act(
                    json!({
                        "type": "setPermission",
                        "appId": app_id,
                        "permission": permission,
                        "decision": decision,
                    }),
                    cx,
                );
            };
            if ghost {
                self.ghost(id, label, off, theme, cx, run)
            } else {
                self.outline(id, label, off, theme, cx, run)
            }
        };
        let grant = decide("tools-grant", "Grant", "grant", false);
        let revoke = decide("tools-revoke", "Revoke", "revoke", false);
        let reset = ios.then(|| decide("tools-reset", "Reset", "reset", true));
        let options: &[(&str, &str)] = if ios {
            &IOS_PERMISSIONS
        } else {
            &ANDROID_PERMISSIONS
        };
        section(
            "Permissions",
            vec![
                self.field(Field::AppId, disabled, theme),
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(dp(6.))
                    .child(self.choice_select(
                        Choice::Permission,
                        options,
                        Some(permission),
                        None,
                        160.,
                        disabled,
                        theme,
                        cx,
                        |this, value, cx| {
                            this.tools.permission = value;
                            cx.notify();
                        },
                    ))
                    .child(grant)
                    .child(revoke)
                    .children(reset)
                    .into_any_element(),
            ],
            !ios,
            theme,
        )
    }

    /// `EventLogSection`: folded; this server streams no simulator events, so open it lists none.
    fn event_log(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let open = self.tools.event_log;
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("tools-event-log")
                    .flex()
                    .w_full()
                    .items_center()
                    .gap(dp(6.))
                    .px(dp(12.))
                    .py(dp(10.))
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .child("Event log")
                    .child(div().ml_auto().child(icon(
                        if open { "chevron-up" } else { "chevron-down" },
                        dp(14.),
                        theme.muted_foreground,
                    )))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tools.event_log = !this.tools.event_log;
                        cx.notify();
                    })),
            )
            .when(open, |log| {
                log.child(
                    div()
                        .border_t_1()
                        .border_color(theme.border)
                        .px(dp(12.))
                        .py(dp(8.))
                        .font_family(crate::prefs::mono_font())
                        .text_size(dp(10.))
                        .line_height(dp(16.25))
                        .text_color(theme.muted_foreground)
                        .child("No events yet."),
                )
            })
            .into_any_element()
    }

    /// `SubmitRow`: a mono field and its action, submitted by Enter or the button.
    fn submit_row(
        &self,
        field: Field,
        label: &'static str,
        disabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
        body: impl Fn(String) -> Value + 'static,
    ) -> AnyElement {
        let empty = self.value(field, cx).is_empty();
        let body = Rc::new(body);
        let submit = {
            let body = body.clone();
            move |this: &mut Self, cx: &mut Context<Self>| {
                let value = this.value(field, cx);
                if value.is_empty() {
                    return;
                }
                this.act_clearing(body(value), vec![field], cx);
            }
        };
        let on_enter = {
            let body = body.clone();
            cx.listener(move |this, event: &gpui_kit::KeyDownEvent, _, cx| {
                if event.keystroke.key == "enter" && !disabled {
                    let value = this.value(field, cx);
                    if !value.is_empty() {
                        this.act_clearing(body(value), vec![field], cx);
                    }
                }
            })
        };
        div()
            .flex()
            .gap(dp(6.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .on_key_down(on_enter)
                    .child(self.field(field, disabled, theme)),
            )
            .child(self.outline(
                ElementId::Name(format!("tools-submit-{field:?}").into()),
                label,
                disabled || empty,
                theme,
                cx,
                submit,
            ))
            .into_any_element()
    }

    /// `Input size="compact" font="mono"`: 28px inside its border, text-xs.
    fn field(&self, field: Field, disabled: bool, theme: &Theme) -> AnyElement {
        let Some(inputs) = &self.tools.inputs else {
            return div().h(dp(30.)).into_any_element();
        };
        let state = inputs.get(field);
        div()
            .flex()
            .w_full()
            .min_w_0()
            .items_center()
            .h(dp(30.))
            .px(dp(9.))
            .rounded(radius())
            .border_1()
            .border_color(theme.input)
            .bg(field_bg(theme))
            .shadow(shadow_xs(theme))
            .font_family(crate::prefs::mono_font())
            .text_xs()
            .when(disabled, |f| f.opacity(0.64))
            .child(
                Input::new(state)
                    .appearance(false)
                    .disabled(disabled)
                    .px_0()
                    .h(dp(26.))
                    .text_xs(),
            )
            .into_any_element()
    }

    fn outline(
        &self,
        id: impl Into<ElementId>,
        label: &'static str,
        disabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
        run: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        outline_button(id, None, label, true, theme)
            .px(dp(7.))
            .when(disabled, |b| b.opacity(0.64).cursor_default())
            .when(!disabled, |b| {
                b.on_click(cx.listener(move |this, _, _, cx| run(this, cx)))
            })
            .into_any_element()
    }

    fn ghost(
        &self,
        id: &'static str,
        label: &'static str,
        disabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
        run: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        ghost_button(id, None, Some(label.into()), 24., theme)
            .px(dp(7.))
            .when(disabled, |b| b.opacity(0.64).cursor_default())
            .when(!disabled, |b| {
                b.on_click(cx.listener(move |this, _, _, cx| run(this, cx)))
            })
            .into_any_element()
    }

    /// `Toggle` in a segmented `ToggleGroup`.
    #[allow(clippy::too_many_arguments)]
    fn toggle(
        &self,
        id: &'static str,
        label: &'static str,
        pressed: bool,
        disabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
        run: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let hover = theme.accent;
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .h(dp(24.))
            .px(dp(11.))
            .rounded(dp(6.))
            .text_sm()
            .line_height(dp(20.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if pressed {
                theme.foreground
            } else {
                theme.muted_foreground
            })
            .when(pressed, |t| {
                t.bg(crate::diff::header::segmented_active(theme))
                    .shadow(shadow_xs(theme))
            })
            .when(disabled, |t| t.opacity(0.64))
            .when(!disabled, |t| {
                t.cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !pressed {
                            run(this, cx);
                        }
                    }))
            })
            .child(label)
            .into_any_element()
    }

    fn switch_row(
        &self,
        label: &'static str,
        checked: Option<bool>,
        disabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
        run: impl Fn(&mut Self, bool, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let on = checked.unwrap_or(false);
        let off = disabled || checked.is_none();
        let thumb = if on || !theme.is_dark() {
            theme.background
        } else {
            theme.muted_foreground
        };
        // `Switch size="sm"`: a 26x16 track and a 12px thumb.
        let switch = div()
            .id(ElementId::Name(format!("tools-switch-{label}").into()))
            .flex()
            .flex_none()
            .items_center()
            .w(dp(26.))
            .h(dp(16.))
            .p(dp(2.))
            .rounded_full()
            .bg(if on { theme.primary } else { theme.input })
            .when(on, Styled::justify_end)
            .when(off, |s| s.opacity(0.64))
            .when(!off, |s| {
                s.cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| run(this, !on, cx)))
            })
            .child(
                div()
                    .size(dp(12.))
                    .rounded_full()
                    .bg(thumb)
                    .shadow(shadow_xs(theme)),
            );
        row(label, switch.into_any_element(), theme)
    }

    /// `ChoiceSelect`: an xs trigger and its popup; `Preset…` (no options passed) lists the
    /// location presets and sets the fields as it applies one.
    #[allow(clippy::too_many_arguments)]
    fn choice_select(
        &self,
        choice: Choice,
        options: &[(&'static str, &'static str)],
        value: Option<&str>,
        placeholder: Option<&str>,
        width: f32,
        disabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
        pick: impl Fn(&mut Self, &'static str, &mut Context<Self>) + Clone + 'static,
    ) -> AnyElement {
        let current = options.iter().find(|(v, _)| Some(*v) == value);
        let (label, muted) = match current {
            Some((_, label)) => ((*label).to_owned(), false),
            None => (placeholder.unwrap_or("Unknown").to_owned(), true),
        };
        let open = self.tools.choice == Some(choice);
        let hover = if theme.is_dark() {
            fade(theme.input, 0.5)
        } else {
            fade(theme.accent, 0.5)
        };
        let trigger = div()
            .id(ElementId::Name(format!("tools-select-{choice:?}").into()))
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap_1()
            .w(px(width))
            .h(dp(24.))
            .px(dp(7.))
            .rounded(dp(6.))
            .border_1()
            .border_color(theme.input)
            .bg(field_bg(theme))
            .shadow(shadow_xs(theme))
            .text_xs()
            .text_color(if muted {
                theme.muted_foreground
            } else {
                theme.foreground
            })
            .when(disabled, |t| t.opacity(0.64))
            .when(!disabled, |t| {
                t.cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.tools.closed.take().is_some_and(|(open, at)| {
                            open == choice && at.elapsed() < Duration::from_millis(400)
                        }) {
                            return;
                        }
                        this.tools.choice = (this.tools.choice != Some(choice)).then_some(choice);
                        cx.notify();
                    }))
            })
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(icon("chevron-down", dp(14.), theme.icon_muted.opacity(0.8)).flex_none());
        let popup = open.then(|| {
            let mut list = crate::menu::surface(theme)
                .id("device-tools-choice")
                .min_w(px(width))
                .flex()
                .flex_col()
                .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                    if this.tools.choice == Some(choice) {
                        this.tools.choice = None;
                        this.tools.closed = Some((choice, Instant::now()));
                        cx.notify();
                    }
                }));
            if choice == Choice::Preset {
                for (index, (name, latitude, longitude)) in LOCATION_PRESETS.iter().enumerate() {
                    let (latitude, longitude) = (*latitude, *longitude);
                    let row = menu_item(
                        ElementId::Name(format!("tools-preset-{index}").into()),
                        None,
                        *name,
                        false,
                        false,
                        theme,
                    );
                    list = list.child(
                        crate::menu::reachable(row, *name, theme.accent)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.tools.choice = None;
                            this.tools.preset = Some((latitude, longitude));
                            this.act(
                                json!({"type": "setLocation", "latitude": latitude, "longitude": longitude}),
                                cx,
                            );
                        })),
                    );
                }
            } else {
                for (option, label) in options {
                    let option: &'static str = option;
                    let pick = pick.clone();
                    let selected = value == Some(option);
                    let row = menu_item(
                        ElementId::Name(format!("tools-{choice:?}-{option}").into()),
                        None,
                        *label,
                        selected,
                        false,
                        theme,
                    );
                    list = list.child(
                        crate::menu::reachable(row, *label, theme.accent)
                        .when(selected, |row| row.bg(theme.accent))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.tools.choice = None;
                            cx.notify();
                            if !selected {
                                pick(this, option, cx);
                            }
                        })),
                    );
                }
            }
            let anchor = div().absolute().top(dp(28.));
            let anchor = if choice == Choice::Preset {
                anchor.left_0()
            } else {
                anchor.right_0()
            };
            deferred(anchor.child(list)).with_priority(2)
        });
        div()
            .relative()
            .flex_none()
            .child(trigger)
            .children(popup)
            .into_any_element()
    }
}

/// The track of a segmented `ToggleGroup`.
fn segmented(group: gpui_kit::Div, theme: &Theme) -> gpui_kit::Div {
    group
        .gap(dp(2.))
        .p(dp(2.))
        .rounded(radius())
        .bg(theme.input.opacity(0.4))
}

/// `Section`: `px-3 py-2.5`, a muted heading and its rows `gap-2` apart.
fn section(title: &str, children: Vec<AnyElement>, last: bool, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .px(dp(12.))
        .py(dp(10.))
        .when(!last, |s| s.border_b_1().border_color(theme.border))
        .child(
            div()
                .text_xs()
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(SharedString::from(title.to_owned())),
        )
        .children(children)
        .into_any_element()
}

/// `Row`: `min-h-7`, the muted label left and its control right.
fn row(label: &str, control: AnyElement, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .min_h(dp(28.))
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .flex_none()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(SharedString::from(label.to_owned())),
        )
        .child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .justify_end()
                .child(control),
        )
        .into_any_element()
}

fn number(value: &Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
}

/// `fetchDeviceAxTree`'s payload, flattened like the web (iOS tree or Android node list);
/// `None` for an unexpected payload.
fn parse_ax(ios: bool, payload: &Value) -> Option<Vec<AxElement>> {
    if ios {
        let roots = payload.as_array()?;
        let frame = roots.first().and_then(|r| r.get("frame"));
        let screen_w = frame.and_then(|f| number(f, "width")).unwrap_or(1.).max(1.);
        let screen_h = frame
            .and_then(|f| number(f, "height"))
            .unwrap_or(1.)
            .max(1.);
        let mut out = Vec::new();
        let mut stack: Vec<&Value> = roots.iter().rev().collect();
        while let Some(node) = stack.pop() {
            if out.len() >= AX_ELEMENT_LIMIT {
                break;
            }
            let Some(frame) = node.get("frame").filter(|f| f.is_object()) else {
                continue;
            };
            let width = number(frame, "width").unwrap_or(0.);
            let height = number(frame, "height").unwrap_or(0.);
            let covers = (width - screen_w).abs() < 0.5 && (height - screen_h).abs() < 0.5;
            if !covers && width > 0. && height > 0. {
                out.push(AxElement {
                    x: (number(frame, "x").unwrap_or(0.) / screen_w) as f32,
                    y: (number(frame, "y").unwrap_or(0.) / screen_h) as f32,
                    width: (width / screen_w) as f32,
                    height: (height / screen_h) as f32,
                    label: node
                        .get("AXLabel")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                });
            }
            if let Some(children) = node.get("children").and_then(Value::as_array) {
                stack.extend(children.iter().rev());
            }
        }
        return Some(out);
    }
    let nodes: Vec<&Value> = payload
        .get("nodes")?
        .as_array()?
        .iter()
        .filter(|n| n.get("bounds").is_some_and(Value::is_object))
        .collect();
    let root = nodes.first().and_then(|n| n.get("bounds"));
    let screen_w = root.and_then(|b| number(b, "right")).unwrap_or(1.).max(1.);
    let screen_h = root.and_then(|b| number(b, "bottom")).unwrap_or(1.).max(1.);
    Some(
        nodes
            .iter()
            .skip(1)
            .filter_map(|node| {
                let bounds = node.get("bounds")?;
                let left = number(bounds, "left").unwrap_or(0.);
                let top = number(bounds, "top").unwrap_or(0.);
                let width = (number(bounds, "right").unwrap_or(left) - left) / screen_w;
                let height = (number(bounds, "bottom").unwrap_or(top) - top) / screen_h;
                let text = node.get("text").and_then(Value::as_str).unwrap_or_default();
                let description = node
                    .get("contentDescription")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let label = if text.is_empty() { description } else { text };
                if width >= 0.95 && height >= 0.9 {
                    return None;
                }
                if label.is_empty() && node.get("clickable") != Some(&Value::Bool(true)) {
                    return None;
                }
                Some(AxElement {
                    x: (left / screen_w) as f32,
                    y: (top / screen_h) as f32,
                    width: width as f32,
                    height: height as f32,
                    label: label.to_owned(),
                })
            })
            .collect(),
    )
}
