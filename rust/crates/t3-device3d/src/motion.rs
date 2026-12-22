//! `deviceMotion.ts`, `deviceFraming.ts` and `deviceViewSnap.ts`: the phone's orbit springs and
//! the camera that keeps it framed. Times are milliseconds, as `performance.now()`.

use crate::math::{Box3, Quat, Vec3, vec3};

/// Rotation vector (axis times angle) of `q`; `q` and `-q` are the same rotation.
fn rotation_vector(q: Quat) -> Vec3 {
    let mut q = q.normalize();
    if q.w < 0. {
        q = Quat {
            x: -q.x,
            y: -q.y,
            z: -q.z,
            w: -q.w,
        };
    }
    let length = (q.x * q.x + q.y * q.y + q.z * q.z).sqrt();
    if length < 1e-8 {
        Vec3::ZERO
    } else {
        vec3(q.x, q.y, q.z) * (2. * length.atan2(q.w) / length)
    }
}

fn from_vector(v: Vec3) -> Quat {
    let angle = v.length();
    if angle < 1e-8 {
        Quat::IDENTITY
    } else {
        Quat::from_axis_angle(v * (1. / angle), angle)
    }
}

/// `nearestDeviceView` with the phone viewer's one snap: the rest pose, turned at most a third
/// of a half turn about y.
pub fn nearest_view(rotation: Quat) -> Quat {
    let limit = std::f32::consts::PI / 3.;
    let relative = rotation;
    let turn = 2. * relative.y.atan2(relative.w);
    let yaw = turn.sin().atan2(turn.cos()).clamp(-limit, limit);
    Quat::from_axis_angle(vec3(0., 1., 0.), yaw)
}

const GAIN: f32 = 0.006;
const RESPONSE: f32 = 0.5;
const DAMPING: f32 = 0.78;
const FREQUENCY: f32 = 2. * std::f32::consts::PI / RESPONSE;
const DECAY: f32 = FREQUENCY * DAMPING;
const STEP_SECONDS: f32 = 1. / 120.;
const FLICK_THRESHOLD: f32 = 4.5;
const FLICK_LIMIT: f32 = 22.;
const SPIN_DECAY: f32 = 1.1;
const SETTLE_FREQUENCY: f32 = 2.;

struct Spring {
    at: f64,
    rotation: Quat,
    velocity: Vec3,
    steps: u32,
}

struct Spin {
    at: f64,
    rotation: Quat,
    velocity: Vec3,
    correction: Vec3,
}

struct Drag {
    start: Quat,
    rest: Quat,
    x: f32,
    y: f32,
    error: Vec3,
    at: f64,
}

pub struct Motion {
    pub rotation: Quat,
    target: Quat,
    velocity: Vec3,
    gesture_velocity: Vec3,
    spring: Option<Spring>,
    spin: Option<Spin>,
    drag: Option<Drag>,
    held: bool,
    interrupted_drag: bool,
    last_input: f64,
}

impl Default for Motion {
    fn default() -> Self {
        Self {
            rotation: Quat::IDENTITY,
            target: Quat::IDENTITY,
            velocity: Vec3::ZERO,
            gesture_velocity: Vec3::ZERO,
            spring: None,
            spin: None,
            drag: None,
            held: false,
            interrupted_drag: false,
            last_input: f64::NEG_INFINITY,
        }
    }
}

impl Motion {
    fn begin_spring(&mut self, next: Quat, now: f64) {
        self.target = next.normalize();
        self.spring = Some(Spring {
            at: now,
            rotation: self.rotation,
            velocity: self.velocity,
            steps: 0,
        });
    }

    fn release(&mut self, now: f64) {
        let Some(drag) = self.drag.take() else { return };
        if now - self.last_input > 100. {
            self.gesture_velocity = Vec3::ZERO;
        }
        let prediction = self
            .target
            .premul(from_vector(self.gesture_velocity * 0.085));
        self.velocity =
            (self.velocity * 0.2 + self.gesture_velocity * 0.8).clamp_length(FLICK_LIMIT);
        let moved = drag.x != 0. || drag.y != 0.;
        if moved && self.velocity.length() >= FLICK_THRESHOLD {
            let projected = self
                .rotation
                .premul(from_vector(self.velocity * (1. / SPIN_DECAY)));
            self.target = nearest_view(projected).normalize();
            self.spin = Some(Spin {
                at: now,
                rotation: self.rotation,
                velocity: self.velocity,
                correction: rotation_vector(self.target.times(projected.invert())),
            });
            return;
        }
        if moved {
            self.begin_spring(nearest_view(prediction), now);
        } else {
            self.begin_spring(drag.rest, now);
        }
    }

    /// Steps the springs to `now`; true when the pose moved.
    pub fn advance(&mut self, now: f64) -> bool {
        if self.held || !now.is_finite() {
            return false;
        }
        if let Some(spin) = &self.spin {
            let seconds = ((now - spin.at) / 1000.).max(0.) as f32;
            let coast = (-SPIN_DECAY * seconds).exp();
            let settle = (-SETTLE_FREQUENCY * seconds).exp();
            let correction =
                from_vector(spin.correction * (1. - (1. + SETTLE_FREQUENCY * seconds) * settle));
            self.rotation = spin
                .rotation
                .premul(from_vector(spin.velocity * ((1. - coast) / SPIN_DECAY)))
                .premul(correction)
                .normalize();
            self.velocity = correction.rotate(spin.velocity * coast)
                + spin.correction * (SETTLE_FREQUENCY * SETTLE_FREQUENCY * seconds * settle);
            if self.rotation.angle_to(self.target) < 0.01 && self.velocity.length() < 0.08 {
                self.spin = None;
                self.rotation = self.target;
                self.velocity = Vec3::ZERO;
            }
            return true;
        }
        if let Some(drag) = &mut self.drag {
            let seconds = ((now - drag.at) / 1000.).clamp(0., 0.05) as f32;
            drag.at = now;
            let steps = (seconds * 120.).ceil() as u32;
            let dt = if steps > 0 {
                seconds / steps as f32
            } else {
                0.
            };
            for _ in 0..steps {
                let mut error = rotation_vector(self.target.times(self.rotation.invert()));
                if error.length_sq() > 1e-10 {
                    let axis = error.normalize();
                    let turns = ((drag.error.dot(axis) - error.length())
                        / (2. * std::f32::consts::PI))
                        .round();
                    error += axis * (turns * 2. * std::f32::consts::PI);
                }
                drag.error = error;
                let omega = 2. * std::f32::consts::PI / 0.68;
                let acceleration = error.clamp_length(1.2) * (omega * omega)
                    + self.velocity * (-2. * 1.12 * omega);
                self.velocity = (self.velocity + acceleration * dt).clamp_length(9.);
                self.rotation = self
                    .rotation
                    .premul(from_vector(self.velocity * dt))
                    .normalize();
            }
            return steps > 0;
        }
        let Some(spring) = &mut self.spring else {
            return false;
        };
        let seconds = ((now - spring.at) / 1000.).max(0.) as f32;
        let steps = ((seconds / STEP_SECONDS).floor() as u32).min(240);
        let target = self.target;
        let integrate = |q: &mut Quat, speed: &mut Vec3, dt: f32| {
            let error = rotation_vector(target.times(q.invert()));
            let acceleration = error * (FREQUENCY * FREQUENCY) + *speed * (-2. * DECAY);
            *speed = (*speed + acceleration * dt).clamp_length(9.);
            *q = q.premul(from_vector(*speed * dt)).normalize();
        };
        while spring.steps < steps {
            integrate(&mut spring.rotation, &mut spring.velocity, STEP_SECONDS);
            spring.steps += 1;
        }
        let (mut next_rotation, mut next_velocity) = (spring.rotation, spring.velocity);
        integrate(&mut next_rotation, &mut next_velocity, STEP_SECONDS);
        let fraction = ((seconds - steps as f32 * STEP_SECONDS) / STEP_SECONDS).min(1.);
        self.rotation = spring.rotation.slerp(next_rotation, fraction);
        self.velocity = spring.velocity.lerp(next_velocity, fraction);
        if steps == 240
            || (self.rotation.angle_to(self.target) < 0.0005 && self.velocity.length() < 0.005)
        {
            self.rotation = self.target;
            self.velocity = Vec3::ZERO;
            self.spring = None;
        }
        true
    }

    fn begin_drag(&mut self, now: f64) {
        if self.held || self.drag.is_some() {
            return;
        }
        self.advance(now);
        self.drag = Some(Drag {
            start: self.rotation,
            rest: self.target,
            x: 0.,
            y: 0.,
            error: Vec3::ZERO,
            at: now,
        });
        self.target = self.rotation;
        self.gesture_velocity = Vec3::ZERO;
        self.last_input = f64::NEG_INFINITY;
        self.spring = None;
        self.spin = None;
    }

    pub fn set_pose(&mut self, next: Quat, now: f64, immediate: bool) {
        self.advance(now);
        self.drag = None;
        self.spin = None;
        self.begin_spring(next, now);
        if immediate {
            self.rotation = self.target;
            self.velocity = Vec3::ZERO;
            self.spring = None;
        }
    }

    pub fn drag_active(&mut self, active: bool, now: f64) {
        if active {
            if self.drag.is_some() || self.spin.is_some() {
                self.advance(now);
                self.drag = None;
                self.spin = None;
            }
            self.begin_drag(now);
        } else {
            self.advance(now);
            self.release(now);
        }
    }

    /// A drag of `x`, `y` pixels.
    pub fn orbit(&mut self, x: f32, y: f32, now: f64) {
        if self.held || !(x.is_finite() && y.is_finite() && now.is_finite()) || (x == 0. && y == 0.)
        {
            return;
        }
        self.advance(now);
        self.begin_drag(now);
        let Some(drag) = &mut self.drag else { return };
        let previous = self.target;
        drag.x += x;
        drag.y += y;
        self.target = from_vector(vec3(drag.y * GAIN, drag.x * GAIN, 0.))
            .times(drag.start)
            .normalize();
        let seconds = ((now - self.last_input) / 1000.) as f32;
        self.gesture_velocity = rotation_vector(self.target.times(previous.invert()));
        if seconds > 0. && seconds < 0.1 {
            self.gesture_velocity =
                (self.gesture_velocity * (1. / seconds)).clamp_length(FLICK_LIMIT);
        } else {
            self.gesture_velocity = Vec3::ZERO;
        }
        self.last_input = now;
    }

    pub fn hold(&mut self, active: bool, now: f64) {
        if self.held == active {
            return;
        }
        if active {
            self.interrupted_drag = self.drag.is_some() || self.spin.is_some();
            self.drag = None;
            self.spin = None;
            self.spring = None;
            self.velocity = Vec3::ZERO;
        }
        self.held = active;
        if !active {
            if self.interrupted_drag {
                self.begin_spring(nearest_view(self.rotation), now);
            } else if self.rotation.angle_to(self.target) > 0.0005 {
                self.begin_spring(self.target, now);
            }
            self.interrupted_drag = false;
        }
    }

    pub fn needs_frame(&self) -> bool {
        !self.held
            && (self.spring.is_some()
                || self.spin.is_some()
                || (self.drag.is_some()
                    && (self.rotation.angle_to(self.target) > 0.0005
                        || self.velocity.length() > 0.005)))
    }

    pub fn reset(&mut self, next: Quat, now: f64) {
        self.advance(now);
        self.drag = None;
        self.spin = None;
        self.begin_spring(next, now);
    }
}

/// `createDeviceFraming`: where the camera looks and how far back it stands.
pub struct Framing {
    pub center: Vec3,
    target: Vec3,
    velocity: Vec3,
    bounds: Box3,
    distance: f32,
    target_distance: f32,
    distance_velocity: f32,
    tan_x: f32,
    tan_y: f32,
    at: f64,
    initialized: bool,
    moving: bool,
    held: bool,
}

impl Default for Framing {
    fn default() -> Self {
        Self {
            center: Vec3::ZERO,
            target: Vec3::ZERO,
            velocity: Vec3::ZERO,
            bounds: Box3::EMPTY,
            distance: 1.,
            target_distance: 1.,
            distance_velocity: 0.,
            tan_x: 1.,
            tan_y: 1.,
            at: 0.,
            initialized: false,
            moving: false,
            held: false,
        }
    }
}

impl Framing {
    pub fn advance(&mut self, now: f64, immediate: bool) -> bool {
        if self.held {
            return false;
        }
        let dt = ((now - self.at) / 1000.).max(0.) as f32;
        self.at = now;
        if !self.moving {
            return false;
        }
        let omega = 14.;
        let decay = (-omega * dt).exp();
        let error = self.center - self.target;
        let coefficient = self.velocity + error * omega;
        self.center = (error + coefficient * dt) * decay + self.target;
        self.velocity = (self.velocity + coefficient * (-omega * dt)) * decay;
        let distance_error = self.distance - self.target_distance;
        let distance_coefficient = self.distance_velocity + omega * distance_error;
        self.distance = self.target_distance + (distance_error + distance_coefficient * dt) * decay;
        self.distance_velocity =
            (self.distance_velocity - omega * distance_coefficient * dt) * decay;
        self.moving = (self.center - self.target).length() > 0.0005
            || self.velocity.length() > 0.005
            || (self.distance - self.target_distance).abs() > 0.0005
            || self.distance_velocity.abs() > 0.005;
        if immediate || !self.moving {
            self.center = self.target;
            self.distance = self.target_distance;
            self.velocity = Vec3::ZERO;
            self.distance_velocity = 0.;
            self.moving = false;
        }
        true
    }

    /// `vertical` is half the vertical field of view, in radians.
    pub fn set_bounds(
        &mut self,
        next: Box3,
        vertical: f32,
        aspect: f32,
        now: f64,
        immediate: bool,
    ) {
        if next.is_empty() {
            return;
        }
        self.advance(now, false);
        self.bounds = next;
        self.tan_y = vertical.tan();
        self.tan_x = self.tan_y * aspect;
        self.target = next.center();
        self.target.z = 0.;
        let size = next.size();
        self.target_distance =
            ((size.x / self.tan_x).max(size.y / self.tan_y) * 0.565 + next.max.z).max(1.);
        self.moving = true;
        let first = !self.initialized;
        self.advance(now, immediate || first);
        self.initialized = true;
    }

    pub fn distance(&self) -> f32 {
        let b = &self.bounds;
        let clearance = ((b.min.x - self.center.x).abs() / self.tan_x)
            .max((b.max.x - self.center.x).abs() / self.tan_x)
            .max((b.min.y - self.center.y).abs() / self.tan_y)
            .max((b.max.y - self.center.y).abs() / self.tan_y);
        self.distance.max(clearance * 1.02 + b.max.z).max(1.)
    }

    pub fn hold(&mut self, active: bool, now: f64) {
        self.held = active;
        self.at = now;
    }

    pub fn needs_frame(&self) -> bool {
        self.moving && !self.held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_released_orbit_settles_on_a_yaw_and_stops() {
        let mut motion = Motion::default();
        motion.drag_active(true, 0.);
        for i in 1..=10 {
            motion.orbit(10., 5., f64::from(i) * 16.);
            motion.advance(f64::from(i) * 16.);
        }
        motion.drag_active(false, 400.);
        let mut now = 400.;
        while motion.needs_frame() && now < 10_000. {
            now += 16.;
            motion.advance(now);
        }
        assert!(!motion.needs_frame(), "still moving at {now}");
        // Pitch springs back; only a turn about y is kept.
        assert!(motion.rotation.x.abs() < 1e-3 && motion.rotation.z.abs() < 1e-3);
        assert!(motion.rotation.y.abs() > 0.05);
        motion.reset(Quat::IDENTITY, now);
        while motion.needs_frame() {
            now += 16.;
            motion.advance(now);
        }
        assert!(motion.rotation.angle_to(Quat::IDENTITY) < 1e-3);
    }
}
