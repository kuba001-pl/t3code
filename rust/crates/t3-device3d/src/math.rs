//! The little linear algebra three.js gives the viewer: vectors, quaternions, column-major 4x4s.

use std::ops::{Add, AddAssign, Mul, Neg, Sub};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

pub const fn vec3(x: f32, y: f32, z: f32) -> Vec3 {
    Vec3 { x, y, z }
}

impl Vec3 {
    pub const ZERO: Self = vec3(0., 0., 0.);

    pub fn dot(self, o: Self) -> f32 {
        self.x * o.x + self.y * o.y + self.z * o.z
    }
    pub fn cross(self, o: Self) -> Self {
        vec3(
            self.y * o.z - self.z * o.y,
            self.z * o.x - self.x * o.z,
            self.x * o.y - self.y * o.x,
        )
    }
    pub fn length(self) -> f32 {
        self.dot(self).sqrt()
    }
    pub fn length_sq(self) -> f32 {
        self.dot(self)
    }
    pub fn normalize(self) -> Self {
        let l = self.length();
        if l > 0. { self * (1. / l) } else { self }
    }
    /// `clampLength(0, max)`.
    pub fn clamp_length(self, max: f32) -> Self {
        let l = self.length();
        if l > max && l > 0. {
            self * (max / l)
        } else {
            self
        }
    }
    pub fn min(self, o: Self) -> Self {
        vec3(self.x.min(o.x), self.y.min(o.y), self.z.min(o.z))
    }
    pub fn max(self, o: Self) -> Self {
        vec3(self.x.max(o.x), self.y.max(o.y), self.z.max(o.z))
    }
    pub fn lerp(self, o: Self, t: f32) -> Self {
        self + (o - self) * t
    }
}

impl Add for Vec3 {
    type Output = Self;
    fn add(self, o: Self) -> Self {
        vec3(self.x + o.x, self.y + o.y, self.z + o.z)
    }
}
impl AddAssign for Vec3 {
    fn add_assign(&mut self, o: Self) {
        *self = *self + o;
    }
}
impl Sub for Vec3 {
    type Output = Self;
    fn sub(self, o: Self) -> Self {
        vec3(self.x - o.x, self.y - o.y, self.z - o.z)
    }
}
impl Mul<f32> for Vec3 {
    type Output = Self;
    fn mul(self, s: f32) -> Self {
        vec3(self.x * s, self.y * s, self.z * s)
    }
}
impl Neg for Vec3 {
    type Output = Self;
    fn neg(self) -> Self {
        vec3(-self.x, -self.y, -self.z)
    }
}

/// A rotation, `x y z w` as three.js stores it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quat {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

impl Default for Quat {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Quat {
    pub const IDENTITY: Self = Self {
        x: 0.,
        y: 0.,
        z: 0.,
        w: 1.,
    };

    pub fn from_axis_angle(axis: Vec3, angle: f32) -> Self {
        let (s, c) = (angle / 2.).sin_cos();
        Self {
            x: axis.x * s,
            y: axis.y * s,
            z: axis.z * s,
            w: c,
        }
    }
    pub fn normalize(self) -> Self {
        let l = (self.x * self.x + self.y * self.y + self.z * self.z + self.w * self.w).sqrt();
        if l == 0. {
            Self::IDENTITY
        } else {
            Self {
                x: self.x / l,
                y: self.y / l,
                z: self.z / l,
                w: self.w / l,
            }
        }
    }
    /// The inverse of a unit quaternion.
    pub fn invert(self) -> Self {
        Self {
            x: -self.x,
            y: -self.y,
            z: -self.z,
            w: self.w,
        }
    }
    /// `a.multiply(b)`: rotation `b`, then `a`.
    pub fn times(self, b: Self) -> Self {
        let a = self;
        Self {
            x: a.x * b.w + a.w * b.x + a.y * b.z - a.z * b.y,
            y: a.y * b.w + a.w * b.y + a.z * b.x - a.x * b.z,
            z: a.z * b.w + a.w * b.z + a.x * b.y - a.y * b.x,
            w: a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z,
        }
    }
    /// `this.premultiply(q)`: `q * this`.
    pub fn premul(self, q: Self) -> Self {
        q.times(self)
    }
    pub fn dot(self, o: Self) -> f32 {
        self.x * o.x + self.y * o.y + self.z * o.z + self.w * o.w
    }
    /// `angleTo`.
    pub fn angle_to(self, o: Self) -> f32 {
        2. * self.dot(o).abs().clamp(-1., 1.).acos()
    }
    /// `slerp` as three.js implements it.
    pub fn slerp(self, qb: Self, t: f32) -> Self {
        if t == 0. {
            return self;
        }
        if t == 1. {
            return qb;
        }
        let (x, y, z, w) = (self.x, self.y, self.z, self.w);
        let mut cos_half = w * qb.w + x * qb.x + y * qb.y + z * qb.z;
        let mut b = qb;
        if cos_half < 0. {
            b = Self {
                x: -qb.x,
                y: -qb.y,
                z: -qb.z,
                w: -qb.w,
            };
            cos_half = -cos_half;
        }
        if cos_half >= 1. {
            return self;
        }
        let sqr_sin = 1. - cos_half * cos_half;
        if sqr_sin <= f32::EPSILON {
            let s = 1. - t;
            return Self {
                x: s * x + t * b.x,
                y: s * y + t * b.y,
                z: s * z + t * b.z,
                w: s * w + t * b.w,
            }
            .normalize();
        }
        let sin_half = sqr_sin.sqrt();
        let half = sin_half.atan2(cos_half);
        let ra = ((1. - t) * half).sin() / sin_half;
        let rb = (t * half).sin() / sin_half;
        Self {
            x: x * ra + b.x * rb,
            y: y * ra + b.y * rb,
            z: z * ra + b.z * rb,
            w: w * ra + b.w * rb,
        }
    }
    pub fn rotate(self, v: Vec3) -> Vec3 {
        // three.js `applyQuaternion`.
        let (qx, qy, qz, qw) = (self.x, self.y, self.z, self.w);
        let tx = 2. * (qy * v.z - qz * v.y);
        let ty = 2. * (qz * v.x - qx * v.z);
        let tz = 2. * (qx * v.y - qy * v.x);
        vec3(
            v.x + qw * tx + qy * tz - qz * ty,
            v.y + qw * ty + qz * tx - qx * tz,
            v.z + qw * tz + qx * ty - qy * tx,
        )
    }
}

/// Column-major, as three.js `Matrix4.elements`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mat4(pub [f32; 16]);

impl Mat4 {
    pub const IDENTITY: Self = Self([
        1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
    ]);

    pub fn mul(&self, b: &Self) -> Self {
        let a = &self.0;
        let b = &b.0;
        let mut out = [0.; 16];
        for c in 0..4 {
            for r in 0..4 {
                out[c * 4 + r] = (0..4).map(|k| a[k * 4 + r] * b[c * 4 + k]).sum();
            }
        }
        Self(out)
    }
    pub fn from_trs(t: Vec3, q: Quat, s: Vec3) -> Self {
        let (x, y, z, w) = (q.x, q.y, q.z, q.w);
        let (x2, y2, z2) = (x + x, y + y, z + z);
        let (xx, xy, xz) = (x * x2, x * y2, x * z2);
        let (yy, yz, zz) = (y * y2, y * z2, z * z2);
        let (wx, wy, wz) = (w * x2, w * y2, w * z2);
        Self([
            (1. - (yy + zz)) * s.x,
            (xy + wz) * s.x,
            (xz - wy) * s.x,
            0.,
            (xy - wz) * s.y,
            (1. - (xx + zz)) * s.y,
            (yz + wx) * s.y,
            0.,
            (xz + wy) * s.z,
            (yz - wx) * s.z,
            (1. - (xx + yy)) * s.z,
            0.,
            t.x,
            t.y,
            t.z,
            1.,
        ])
    }
    pub fn rotation(q: Quat) -> Self {
        Self::from_trs(Vec3::ZERO, q, vec3(1., 1., 1.))
    }
    pub fn translation(t: Vec3) -> Self {
        Self::from_trs(t, Quat::IDENTITY, vec3(1., 1., 1.))
    }
    pub fn rotation_z(angle: f32) -> Self {
        Self::rotation(Quat::from_axis_angle(vec3(0., 0., 1.), angle))
    }
    pub fn point(&self, p: Vec3) -> Vec3 {
        let e = &self.0;
        vec3(
            e[0] * p.x + e[4] * p.y + e[8] * p.z + e[12],
            e[1] * p.x + e[5] * p.y + e[9] * p.z + e[13],
            e[2] * p.x + e[6] * p.y + e[10] * p.z + e[14],
        )
    }
    pub fn vector(&self, p: Vec3) -> Vec3 {
        let e = &self.0;
        vec3(
            e[0] * p.x + e[4] * p.y + e[8] * p.z,
            e[1] * p.x + e[5] * p.y + e[9] * p.z,
            e[2] * p.x + e[6] * p.y + e[10] * p.z,
        )
    }
    /// The normal matrix's action (inverse transpose of the upper 3x3), for normals.
    pub fn normal(&self, n: Vec3) -> Vec3 {
        let e = &self.0;
        let (a, b, c) = (e[0], e[4], e[8]);
        let (d, f, g) = (e[1], e[5], e[9]);
        let (h, i, j) = (e[2], e[6], e[10]);
        // Cofactor matrix equals det * inverse-transpose; the scale drops out on normalize.
        let m = [
            [f * j - g * i, g * h - d * j, d * i - f * h],
            [c * i - b * j, a * j - c * h, b * h - a * i],
            [b * g - c * f, c * d - a * g, a * f - b * d],
        ];
        vec3(
            m[0][0] * n.x + m[1][0] * n.y + m[2][0] * n.z,
            m[0][1] * n.x + m[1][1] * n.y + m[2][1] * n.z,
            m[0][2] * n.x + m[1][2] * n.y + m[2][2] * n.z,
        )
        .normalize()
    }
}

/// An axis-aligned box; empty until a point is added.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Box3 {
    pub min: Vec3,
    pub max: Vec3,
}

impl Default for Box3 {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl Box3 {
    pub const EMPTY: Self = Self {
        min: vec3(f32::INFINITY, f32::INFINITY, f32::INFINITY),
        max: vec3(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY),
    };
    pub fn is_empty(&self) -> bool {
        self.max.x < self.min.x || self.max.y < self.min.y || self.max.z < self.min.z
    }
    pub fn add(&mut self, p: Vec3) {
        self.min = self.min.min(p);
        self.max = self.max.max(p);
    }
    pub fn union(&mut self, o: &Self) {
        if !o.is_empty() {
            self.add(o.min);
            self.add(o.max);
        }
    }
    pub fn size(&self) -> Vec3 {
        if self.is_empty() {
            Vec3::ZERO
        } else {
            self.max - self.min
        }
    }
    pub fn center(&self) -> Vec3 {
        (self.min + self.max) * 0.5
    }
    /// `applyMatrix4`: the box around the transformed corners.
    pub fn transform(&self, m: &Mat4) -> Self {
        let mut out = Self::EMPTY;
        if self.is_empty() {
            return out;
        }
        for i in 0..8 {
            out.add(m.point(vec3(
                if i & 1 == 0 { self.min.x } else { self.max.x },
                if i & 2 == 0 { self.min.y } else { self.max.y },
                if i & 4 == 0 { self.min.z } else { self.max.z },
            )));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quaternions_compose_like_three() {
        let y = Quat::from_axis_angle(vec3(0., 1., 0.), std::f32::consts::FRAC_PI_2);
        let v = y.rotate(vec3(1., 0., 0.));
        assert!((v.z + 1.).abs() < 1e-5, "{v:?}");
        let m = Mat4::rotation(y);
        let w = m.point(vec3(1., 0., 0.));
        assert!((w.z + 1.).abs() < 1e-5, "{w:?}");
        let back = y.times(y.invert());
        assert!(back.angle_to(Quat::IDENTITY) < 1e-3);
    }
}
