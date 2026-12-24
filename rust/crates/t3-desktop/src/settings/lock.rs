//! `useSettingsControlLock`: why a machine setting cannot be changed from here, and the inert
//! control that says so (`SettingsInertControl`).

use std::sync::Arc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Div, ElementId, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    SharedString, Styled, Window, div,
};
use serde_json::Value;

use super::{SettingsView, store};
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::Tipped;

/// What a setting's row shows for its saved value: the marks after its title, and why its control
/// is locked.
#[derive(Default)]
pub struct Saved {
    pub marks: Option<AnyElement>,
    pub locked: Option<SharedString>,
}

/// A row without marks after its title.
pub fn only_locked(locked: Option<SharedString>) -> Saved {
    Saved {
        marks: None,
        locked,
    }
}

impl From<Option<AnyElement>> for Saved {
    fn from(marks: Option<AnyElement>) -> Self {
        Self {
            marks,
            locked: None,
        }
    }
}

/// The settings of this app whose rows say `devicePreference`; the others stay usable.
const DEVICE_KEYS: [&str; 13] = [
    "boringSidebarEnabled",
    "boringSidebarMultilineRows",
    "browserAutoShowFloatingPreview",
    "browserCustomSearchUrl",
    "browserDefaultAppearance",
    "browserDefaultViewport",
    "browserDefaultZoomFactor",
    "browserLinkTarget",
    "browserRecordingFrameRate",
    "browserRecordingShowKeyPresses",
    "browserRecordingShowMousePresses",
    "browserSearchEngine",
    "resizeImageAttachments",
];

/// `isManagedSettingPath`.
fn is_managed(policy: &Value, path: &str) -> bool {
    let inside = |inner: &str, outer: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('.'))
    };
    let locked = policy["lockedSettings"].as_array();
    locked.is_some_and(|locked| {
        let mut locked = locked.iter().filter_map(Value::as_str);
        locked.any(|locked| locked == path || inside(locked, path) || inside(path, locked))
    })
}

impl SettingsView {
    /// `devicePreference`: such a row is read-only while a project is picked, on every page.
    pub fn device_lock(&self, device: bool) -> Option<SharedString> {
        let picked = device && self.selected_project.is_some();
        picked.then(|| t("Saved on this device. Select All projects to change it.").into())
    }

    /// Why no machine in scope lets this app change the setting, or `None` when it can.
    pub fn lock(&self, key: &str, cx: &App) -> Option<SharedString> {
        if store::is_client_key(key) {
            return self.device_lock(DEVICE_KEYS.contains(&key));
        }
        let targets = self.targets(cx);
        let host = self.host.read(cx);
        let machines = || targets.iter().map(|target| host.machine(*target));
        let managed = machines()
            .map(|machine| &machine.server_config["managedPolicy"])
            .find(|policy| is_managed(policy, key));
        if let Some(policy) = managed {
            let organization = policy["organization"].as_str().unwrap_or_default();
            return Some(tr!("Managed by {organization}.", organization).into());
        }
        if targets.is_empty() {
            return Some(
                t("This connection lacks permission to change settings on the selected environment.")
                    .into(),
            );
        }
        let refusing: Vec<&str> = machines()
            .filter(|machine| machine.grants.deny("settings:write"))
            .map(crate::session::Machine::environment_label)
            .collect();
        if !refusing.is_empty() {
            let names = refusing.join(", ");
            let reason = tr!(
                "This connection lacks permission to change settings on {environments}.",
                environments = names
            );
            return Some(reason.into());
        }
        (self.in_project() && !super::is_project_key(key))
            .then(|| t("Environment-wide setting. Select an environment to change it.").into())
    }
}

/// `inert` around a part of a page: readable and scrollable, and out of reach of the pointer and
/// of Tab. Where the web says so with the look too, it is `dim`.
pub fn area(id: impl Into<ElementId>, content: impl IntoElement, locked: bool, dim: bool) -> Div {
    div()
        .relative()
        .when(locked && dim, |area| area.opacity(0.5))
        .map(|area| {
            if locked {
                area.child(held(id, content.into_any_element()))
            } else {
                area.child(content)
            }
        })
}

/// The control as it looks, taking neither the pointer nor the keyboard.
pub fn held(id: impl Into<ElementId>, content: AnyElement) -> Held {
    Held {
        id: id.into(),
        content,
    }
}

#[derive(IntoElement)]
pub struct Held {
    id: ElementId,
    content: AnyElement,
}

/// More stops than any locked part holds.
const MOST_STOPS: usize = 500;

impl RenderOnce for Held {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = ElementId::NamedChild(Arc::new(self.id), "held".into());
        let inside = window.use_keyed_state(id, cx, |_, cx| cx.focus_handle());
        let inside = inside.read(cx).clone();
        if inside.contains_focused(window, cx) {
            let inside = inside.clone();
            window.defer(cx, move |window, cx| {
                // GPUI has no `inert`: a focus that Tab brought in here goes on to what follows.
                let back = window.modifiers().shift;
                for _ in 0..MOST_STOPS {
                    if !inside.contains_focused(window, cx) {
                        break;
                    }
                    if back {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                }
            });
        }
        let cover = div().id("locked").absolute().inset_0();
        div()
            .relative()
            .track_focus(&inside)
            .child(self.content)
            .child(cover.block_mouse_except_scroll())
    }
}

/// Dims a control and keeps the pointer off it; hovering or focusing it says why.
pub fn inert(
    id: SharedString,
    reason: SharedString,
    control: AnyElement,
    theme: &Theme,
) -> AnyElement {
    let ring = theme.ring;
    div()
        .relative()
        .child(div().opacity(0.5).child(held(id.clone(), control)))
        .child(
            div()
                .id(id)
                .absolute()
                .inset_0()
                .occlude()
                .rounded(dp(6.))
                .tab_index(0)
                .focus_visible(move |style| style.border_2().border_color(ring))
                .tip(reason),
        )
        .into_any_element()
}
