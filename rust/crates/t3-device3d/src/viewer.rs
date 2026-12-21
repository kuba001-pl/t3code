//! `createPhoneViewer`: the phone's scene, pose and camera, and what a frame of it needs. It owns
//! no window and no thread; the panel asks for a [`Job`] whenever [`Viewer::needs_frame`] or a
//! change says so, and renders it wherever it likes.

use std::sync::Arc;

use crate::math::{Box3, Mat4, Quat, Vec3, vec3};
use crate::model::{Model, Shading};
use crate::motion::{Framing, Motion};
use crate::phone::{self, Profile, SCREEN_HEIGHT};
use crate::render::{DisplayMap, Job, transform};

const FOV: f32 = 32.;
const ORIENTATION_TURN_MS: f64 = 450.;

/// The screen the stream reports: its size and orientation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    pub orientation: Orientation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Orientation {
    Portrait,
    PortraitUpsideDown,
    LandscapeLeft,
    LandscapeRight,
}

/// `phoneDisplayLayout`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub aspect: f32,
    pub rotation: f32,
    pub raw_landscape: bool,
}

pub fn layout(screen: Option<Screen>, raw: (u32, u32)) -> Layout {
    let width = if raw.0 > 0 {
        raw.0
    } else {
        screen.map_or(900, |s| s.width)
    } as f32;
    let height = if raw.1 > 0 {
        raw.1
    } else {
        screen.map_or(1950, |s| s.height)
    } as f32;
    let rotation = match screen.map(|s| s.orientation) {
        Some(Orientation::LandscapeLeft) => -std::f32::consts::FRAC_PI_2,
        Some(Orientation::LandscapeRight) => std::f32::consts::FRAC_PI_2,
        Some(Orientation::PortraitUpsideDown) => std::f32::consts::PI,
        _ => 0.,
    };
    Layout {
        aspect: width.min(height) / width.max(height),
        rotation,
        raw_landscape: width > height,
    }
}

/// A scene the viewer shows: the generated phone or an imported model.
struct Scene {
    model: Arc<Model>,
    width: f32,
    height: f32,
    screen_width: f32,
    /// The screen meshes, for hit tests.
    screen_meshes: Vec<usize>,
    imported: bool,
}

fn generated(layout: &Layout, profile: &Profile) -> Scene {
    let built = phone::build(layout.aspect, profile);
    Scene {
        model: Arc::new(built.model),
        width: built.width,
        height: built.height,
        screen_width: built.screen_width,
        screen_meshes: vec![built.screen_mesh],
        imported: false,
    }
}

/// `createImportedPhoneScene`: the model must have one normalized `device-screen`.
fn imported(model: &Model, accessory: Option<&Model>) -> Result<Scene, String> {
    let screens: Vec<usize> = model
        .meshes
        .iter()
        .enumerate()
        .filter(|(_, m)| model.materials[m.material].shading == Shading::Screen)
        .map(|(i, _)| i)
        .collect();
    let mut screen = Box3::EMPTY;
    for &i in &screens {
        screen.union(&model.meshes[i].bounds);
    }
    let size = screen.size();
    if screens.is_empty()
        || (size.y - SCREEN_HEIGHT).abs() > 0.001
        || (screen.min.x + screen.max.x).abs() > 0.001
        || (screen.min.y + screen.max.y).abs() > 0.001
        || size.z > 0.001
    {
        return Err("Device model display is not normalized".into());
    }
    let bounds = model.bounds();
    let mut merged = model.clone();
    if let Some(accessory) = accessory {
        merged.extend(accessory);
    }
    Ok(Scene {
        model: Arc::new(merged),
        width: bounds.size().x,
        height: bounds.size().y,
        screen_width: size.x,
        screen_meshes: screens,
        imported: true,
    })
}

pub struct Viewer {
    scene: Scene,
    model: Option<Arc<Model>>,
    accessory: Option<Arc<Model>>,
    accessory_bounds: Option<Box3>,
    profile: Profile,
    screen: Option<Screen>,
    raw: (u32, u32),
    layout: Layout,
    orientation: f32,
    turn: Option<(f32, f32, f64)>,
    motion: Motion,
    framing: Framing,
    viewport: (f32, f32, f32),
    camera_aspect: f32,
    /// Set by every change; cleared by [`Viewer::job`].
    dirty: bool,
}

impl Viewer {
    pub fn new(profile: Profile, model: Option<Arc<Model>>) -> Self {
        let layout = layout(None, (0, 0));
        let mut viewer = Self {
            scene: generated(&layout, &profile),
            model: None,
            accessory: None,
            accessory_bounds: None,
            profile,
            screen: None,
            raw: (0, 0),
            layout,
            orientation: layout.rotation,
            turn: None,
            motion: Motion::default(),
            framing: Framing::default(),
            viewport: (0., 0., 1.),
            camera_aspect: 1.,
            dirty: true,
        };
        viewer.set_model(model);
        viewer
    }

    fn rebuild(&mut self) {
        self.scene = self
            .model
            .as_ref()
            .and_then(|m| imported(m, self.accessory.as_deref()).ok())
            .unwrap_or_else(|| generated(&self.layout, &self.profile));
        self.fit(true);
        self.dirty = true;
    }

    pub fn set_model(&mut self, model: Option<Arc<Model>>) {
        let same = match (&model, &self.model) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same && self.scene.imported == model.is_some() {
            return;
        }
        if !same {
            self.accessory = None;
            self.accessory_bounds = None;
        }
        self.model = model;
        self.rebuild();
    }

    /// The Magic Keyboard (`setAccessory`); only with an imported model.
    pub fn set_accessory(&mut self, accessory: Option<Arc<Model>>) {
        let accessory = accessory.filter(|_| self.model.is_some());
        let same = match (&accessory, &self.accessory) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        self.accessory_bounds = accessory.as_ref().map(|a| a.bounds());
        self.accessory = accessory;
        self.rebuild();
    }

    pub fn has_imported_model(&self) -> bool {
        self.scene.imported
    }

    /// `setScreen` / `frameUpdated`: the stream's screen and the frame's own size.
    pub fn set_screen(&mut self, screen: Option<Screen>, raw: (u32, u32), profile: Profile, now: f64) {
        self.screen = screen;
        self.raw = raw;
        let next = layout(screen, raw);
        let changed = profile != self.profile
            || next.aspect != self.layout.aspect
            || next.raw_landscape != self.layout.raw_landscape
            || next.rotation != self.layout.rotation;
        if !changed {
            return;
        }
        let rebuild = !self.scene.imported && (profile != self.profile || next.aspect != self.layout.aspect);
        let rotated = next.rotation != self.layout.rotation;
        self.layout = next;
        self.profile = profile;
        if rebuild {
            self.scene = generated(&self.layout, &self.profile);
        }
        if rotated {
            if profile.id.starts_with("android") && !self.scene.imported {
                let difference = (next.rotation - self.orientation)
                    .sin()
                    .atan2((next.rotation - self.orientation).cos());
                self.turn = Some((self.orientation, self.orientation + difference, now));
            } else {
                self.turn = None;
                self.orientation = next.rotation;
            }
        }
        self.fit(self.turn.is_none());
        self.dirty = true;
    }

    pub fn resize(&mut self, width: f32, height: f32, ratio: f32) {
        if !(width.is_finite() && height.is_finite()) || width <= 0. || height <= 0. {
            return;
        }
        let ratio = ratio.clamp(1., 2.);
        if self.viewport == (width, height, ratio) {
            return;
        }
        self.viewport = (width, height, ratio);
        self.fit(true);
        self.dirty = true;
    }

    fn transform(&self) -> Mat4 {
        transform(self.motion.rotation, self.orientation)
    }

    fn fit(&mut self, immediate: bool) {
        let (w, h, _) = self.viewport;
        if w == 0. || h == 0. {
            return;
        }
        self.camera_aspect = w / h;
        let m = self.transform();
        let mut bounds = Box3::EMPTY;
        for mesh in &self.scene.model.meshes {
            bounds.union(&mesh.bounds.transform(&m));
        }
        self.framing.set_bounds(
            bounds,
            FOV.to_radians() / 2.,
            self.camera_aspect,
            now(),
            immediate,
        );
    }

    fn camera(&self) -> Vec3 {
        vec3(
            self.framing.center.x,
            self.framing.center.y,
            self.framing.distance(),
        )
    }

    /// Steps the springs to `now`; true while another frame is needed afterwards.
    pub fn advance(&mut self, now: f64) -> bool {
        if self.motion.advance(now) {
            self.fit(false);
            self.dirty = true;
        }
        if let Some((from, to, at)) = self.turn {
            let progress = ((now - at) / ORIENTATION_TURN_MS).clamp(0., 1.) as f32;
            let eased = progress * progress * (3. - 2. * progress);
            self.orientation = from + (to - from) * eased;
            if progress >= 1. {
                self.turn = None;
            }
            self.fit(false);
            self.dirty = true;
        }
        if self.framing.advance(now, false) {
            self.dirty = true;
        }
        self.needs_frame()
    }

    pub fn needs_frame(&self) -> bool {
        self.motion.needs_frame() || self.framing.needs_frame() || self.turn.is_some()
    }

    /// A change since the last job.
    pub fn dirty(&self) -> bool {
        self.dirty
    }

    /// What to draw now, at `samples` per axis; `None` before the viewport is known.
    pub fn job(&mut self, samples: u32, background: [f32; 3], foreground: [f32; 3]) -> Option<Job> {
        let (w, h, ratio) = self.viewport;
        if w <= 0. || h <= 0. {
            return None;
        }
        self.dirty = false;
        Some(Job {
            model: self.scene.model.clone(),
            transform: self.transform(),
            camera: self.camera(),
            fov: FOV,
            width: (w * ratio).round().max(1.) as u32,
            height: (h * ratio).round().max(1.) as u32,
            samples,
            display: DisplayMap {
                width: self.scene.screen_width,
                height: SCREEN_HEIGHT,
                raw_landscape: self.layout.raw_landscape,
                rotation: self.layout.rotation,
            },
            background,
            foreground,
            scale: ratio,
        })
    }

    /// The screen's size on the view in logical pixels when the phone faces the camera, for
    /// scaling frames to what is drawn.
    pub fn screen_extent(&self) -> (f32, f32) {
        let (w, h, _) = self.viewport;
        let f = 1. / (FOV.to_radians() / 2.).tan();
        let d = self.camera().z - 0.043;
        let scale = f / d.max(0.1) * h / 2.;
        let (sw, sh) = (self.scene.screen_width * scale, SCREEN_HEIGHT * scale);
        if self.layout.raw_landscape { (sh.min(w), sw) } else { (sw.min(w), sh) }
    }

    /// `screenPoint`: the device screen point (0..1) under view point `x`, `y` (0..1), or
    /// `None` off the screen. `captured` continues a touch past the screen's edge.
    pub fn screen_point(&self, x: f32, y: f32, captured: bool) -> Option<(f32, f32)> {
        let (w, h, _) = self.viewport;
        if w <= 0. || h <= 0. {
            return None;
        }
        let f = 1. / (FOV.to_radians() / 2.).tan();
        let camera = self.camera();
        let dir = vec3(
            (x * 2. - 1.) * self.camera_aspect / f,
            (1. - y * 2.) / f,
            -1.,
        )
        .normalize();
        // Into the phone's own space: the inverse of its rotation.
        let inverse = Quat::from_axis_angle(vec3(0., 0., 1.), -self.orientation)
            .mul(self.motion.rotation.invert());
        let origin = inverse.rotate(camera);
        let dir = inverse.rotate(dir);
        let model = &self.scene.model;
        let local = if captured {
            let z = self
                .scene
                .screen_meshes
                .first()
                .map_or(0.043, |&i| model.meshes[i].bounds.max.z);
            if dir.z.abs() < 1e-6 {
                return None;
            }
            let t = (z - origin.z) / dir.z;
            if t < 0. {
                return None;
            }
            origin + dir * t
        } else {
            let mut best: Option<(f32, Vec3)> = None;
            for &i in &self.scene.screen_meshes {
                let mesh = &model.meshes[i];
                for tri in mesh.indices.chunks_exact(3) {
                    let [a, b, c] = [0, 1, 2].map(|k| mesh.positions[tri[k] as usize]);
                    if let Some(t) = ray_triangle(origin, dir, a, b, c)
                        && best.is_none_or(|(bt, _)| t < bt)
                    {
                        best = Some((t, origin + dir * t));
                    }
                }
            }
            // The nearest hit must be the screen, not something in front of it.
            best?.1
        };
        let (sw, sh) = (self.scene.screen_width, SCREEN_HEIGHT);
        let u = ((local.x + sw / 2.) / sw).clamp(0., 1.);
        let v = ((local.y + sh / 2.) / sh).clamp(0., 1.);
        let r = self.layout.rotation;
        let eq = |a: f32, b: f32| (a - b).abs() < 1e-4;
        Some(if eq(r, -std::f32::consts::FRAC_PI_2) {
            (v, u)
        } else if eq(r, std::f32::consts::FRAC_PI_2) {
            (1. - v, 1. - u)
        } else if eq(r, std::f32::consts::PI) {
            (1. - u, v)
        } else {
            (u, 1. - v)
        })
    }

    pub fn orbit(&mut self, dx: f32, dy: f32, now: f64) {
        let (w, h, _) = self.viewport;
        self.motion.orbit(dx * w, dy * h, now);
        self.dirty = true;
    }

    /// `setInteractionActive`.
    pub fn set_interaction(&mut self, active: bool, orbit: bool, now: f64) {
        if orbit {
            self.motion.drag_active(active, now);
        } else {
            self.motion.hold(active, now);
            self.framing.hold(active, now);
        }
        self.dirty = true;
    }

    pub fn reset_pose(&mut self, now: f64) {
        self.motion.reset(Quat::IDENTITY, now);
        self.dirty = true;
    }
}

fn ray_triangle(origin: Vec3, dir: Vec3, a: Vec3, b: Vec3, c: Vec3) -> Option<f32> {
    let (e1, e2) = (b - a, c - a);
    let p = dir.cross(e2);
    let det = e1.dot(p);
    if det.abs() < 1e-9 {
        return None;
    }
    let inv = 1. / det;
    let s = origin - a;
    let u = s.dot(p) * inv;
    if !(0. ..=1.).contains(&u) {
        return None;
    }
    let q = s.cross(e1);
    let v = dir.dot(q) * inv;
    if v < 0. || u + v > 1. {
        return None;
    }
    let t = e2.dot(q) * inv;
    (t > 0.).then_some(t)
}

/// Milliseconds on a monotonic clock, like `performance.now()`.
pub fn now() -> f64 {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_secs_f64()
        * 1000.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_centre_of_the_view_touches_the_centre_of_the_screen() {
        let mut viewer = Viewer::new(phone::ANDROID_PHONE, None);
        viewer.resize(400., 800., 1.);
        viewer.set_screen(
            Some(Screen {
                width: 1080,
                height: 2400,
                orientation: Orientation::Portrait,
            }),
            (1080, 2400),
            phone::ANDROID_PHONE,
            0.,
        );
        let (x, y) = viewer.screen_point(0.5, 0.5, false).expect("hit");
        assert!((x - 0.5).abs() < 0.01 && (y - 0.5).abs() < 0.01, "{x} {y}");
        assert!(viewer.screen_point(0.01, 0.5, false).is_none());
        // Higher on the view is higher on the screen.
        let (_, top) = viewer.screen_point(0.5, 0.3, false).expect("hit");
        assert!(top < 0.5);
    }
}
