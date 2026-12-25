//! The Device panel's 3D view (`DevicePhoneViewport.tsx`, `mountDeviceViewer.ts`,
//! `phoneTrackpad.ts`): the phone from `t3-device3d`, rendered off the UI thread only when its
//! pose, size or screen changes, with touches projected onto its screen and drags or two-finger
//! scrolls turning it. Nothing runs while it is still.

use crate::i18n::t;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use gpui_kit::{Hsla, RenderImage};
use t3_device3d::model::Model;
use t3_device3d::render::{self, Rendered};
use t3_device3d::viewer::{Orientation, Screen, Viewer, now};
use t3_device3d::{ModelId, glb, phone};

/// Parsed models, shared by every view (a GLB parse decodes its WebP textures).
fn cache() -> &'static Mutex<HashMap<&'static str, Arc<Model>>> {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, Arc<Model>>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

fn key(id: Option<ModelId>) -> &'static str {
    match id {
        Some(ModelId::IphoneDuo) => "iphone-duo",
        Some(ModelId::Iphone18Pro) => "iphone-18-pro",
        Some(ModelId::Iphone18ProMax) => "iphone-18-pro-max",
        Some(ModelId::IpadPro13M5) => "ipad-pro-13-m5",
        None => "ipad-pro-13-m5-magic-keyboard",
    }
}

/// The model `id` (or the keyboard for `None`), parsing it on first use; call off the UI thread.
pub fn load(id: Option<ModelId>) -> Option<Arc<Model>> {
    let k = key(id);
    if let Some(model) = cache().lock().ok()?.get(k) {
        return Some(model.clone());
    }
    let bytes = match id {
        Some(id) => t3_device3d::model_bytes(id),
        None => t3_device3d::keyboard_bytes(),
    };
    match glb::load(bytes) {
        Ok(model) => {
            let model = Arc::new(model);
            cache().lock().ok()?.insert(k, model.clone());
            Some(model)
        }
        Err(error) => {
            // `onModelError`: the generated phone stays.
            eprintln!("Device 3D asset could not load: {error}");
            None
        }
    }
}

pub fn cached(id: Option<ModelId>) -> Option<Arc<Model>> {
    cache().lock().ok()?.get(key(id)).cloned()
}

/// What a press on the phone does (`createPhoneInteraction`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    /// A touch on the screen, at its last screen point.
    Touch((f32, f32)),
    /// Turning the phone; the last view point.
    Orbit((f32, f32)),
}

pub struct PhoneView {
    pub device_id: String,
    pub viewer: Viewer,
    pub model: Option<ModelId>,
    pub keyboard: bool,
    /// The composed phone to paint.
    pub image: Option<Arc<RenderImage>>,
    pub rendered: Option<Arc<Rendered>>,
    pub rendering: bool,
    pub composing: bool,
    pub compose_again: bool,
    /// The last render was a quick one (no supersampling) and a sharp one is still owed.
    pub draft: bool,
    pub gesture: Option<Gesture>,
    /// A two-finger scroll is turning the phone (`orbitActive`).
    pub wheel: bool,
    pub wheel_timer: Option<gpui_kit::Task<()>>,
    /// The frame the image was composed with.
    pub frame_id: Option<gpui_kit::ImageId>,
    pub viewport: (f32, f32, f32),
}

impl PhoneView {
    pub fn new(device_id: String, platform: &str, name: &str) -> Self {
        let model = t3_device3d::resolve_model(platform, name);
        // The Duo needs the hinge rig, which this viewer does not have (see `unavailable`).
        let loaded = model
            .filter(|m| *m != ModelId::IphoneDuo)
            .and_then(|m| cached(Some(m)));
        let profile = phone::resolve(
            platform,
            name,
            if platform == "ios" {
                9. / 19.5
            } else {
                9. / 20.
            },
        );
        Self {
            device_id,
            viewer: Viewer::new(profile, loaded),
            model,
            keyboard: false,
            image: None,
            rendered: None,
            rendering: false,
            composing: false,
            compose_again: false,
            draft: false,
            gesture: None,
            wheel: false,
            wheel_timer: None,
            frame_id: None,
            viewport: (0., 0., 1.),
        }
    }

    /// `setScreen` from the stream's newest frame.
    pub fn set_screen(&mut self, platform: &str, name: &str, screen: Option<(u32, u32)>) {
        let Some((w, h)) = screen else { return };
        let profile = phone::resolve(platform, name, w.min(h) as f32 / w.max(h).max(1) as f32);
        self.viewer.set_screen(
            Some(Screen {
                width: w,
                height: h,
                orientation: if w > h {
                    Orientation::LandscapeLeft
                } else {
                    Orientation::Portrait
                },
            }),
            (w, h),
            profile,
            now(),
        );
    }

    /// Something to render: a change, a moving spring, or the sharp pass after a quick one.
    pub fn wants_render(&mut self) -> bool {
        let moving = self.viewer.advance(now());
        !self.rendering && (self.viewer.dirty() || moving || (self.draft && !self.active()))
    }

    /// A gesture or spring is running: quick renders until it settles.
    pub fn active(&self) -> bool {
        self.gesture.is_some() || self.wheel || self.viewer.needs_frame()
    }

    pub fn job(&mut self, background: Hsla, foreground: Hsla) -> Option<render::Job> {
        let quick = self.active();
        let rgb = |c: Hsla| {
            let c = c.to_rgb();
            [c.r, c.g, c.b]
        };
        let job = self
            .viewer
            .job(if quick { 1 } else { 2 }, rgb(background), rgb(foreground))?;
        self.draft = quick;
        Some(job)
    }
}

/// `phoneWheelNavigation` for a GPUI scroll (positive y scrolls content down, the web's negative
/// `deltaY`): the orbit as fractions of the view.
pub fn wheel_orbit(dx: f32, dy: f32, width: f32, height: f32) -> Option<(f32, f32)> {
    if !(dx.is_finite() && dy.is_finite()) || width <= 0. || height <= 0. {
        return None;
    }
    Some((
        (dx / width).clamp(-0.25, 0.25),
        (dy / height).clamp(-0.25, 0.25),
    ))
}

/// `phoneUnavailableReason`, for what this client and server offer.
pub fn unavailable(model: Option<ModelId>, ax_overlay: bool) -> Option<String> {
    if model == Some(ModelId::IphoneDuo) {
        // Hinge control needs serve-sim's `supportsHingeAngle`, which this server never reports.
        Some(tr!(
            "iPhone Duo 3D requires Device Hub {version} or newer",
            version = "0.11.0"
        ))
    } else if ax_overlay {
        Some(t("Turn off accessibility frames to use 3D").into())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolls_turn_the_phone_like_the_web() {
        // Two-finger scroll to the right (web deltaX < 0) turns it right, capped at a quarter.
        assert_eq!(wheel_orbit(40., 0., 400., 800.), Some((0.1, 0.)));
        assert_eq!(wheel_orbit(400., -1000., 400., 800.), Some((0.25, -0.25)));
        assert_eq!(wheel_orbit(1., 1., 0., 800.), None);
    }

    #[test]
    fn explains_why_3d_is_off() {
        assert!(unavailable(Some(ModelId::IphoneDuo), false).is_some());
        assert_eq!(
            unavailable(None, true).as_deref(),
            Some("Turn off accessibility frames to use 3D")
        );
        assert_eq!(unavailable(Some(ModelId::Iphone18Pro), false), None);
    }
}
