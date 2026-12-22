//! `phoneScene.ts`: the phone T3 draws when it has no model for a device (every Android device,
//! and Apple ones without a GLB), built from the `shapeProfile.ts` profiles.

use crate::math::{Vec3, vec3};
use crate::model::{Material, Mesh, Model, srgb_hex};

pub const SCREEN_HEIGHT: f32 = 2.2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
}

/// `DeviceShapeProfile`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Profile {
    pub id: &'static str,
    pub bezel: f32,
    pub body_radius: f32,
    pub screen_radius: f32,
    pub depth: f32,
    pub back_color: u32,
    pub buttons: &'static [(Edge, f32, f32)],
    pub camera: Camera,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub width: f32,
    pub height: f32,
    pub inset_x: f32,
    pub inset_y: f32,
    pub lens_radius: f32,
    pub lenses: &'static [(f32, f32)],
    pub flash: Option<(f32, f32)>,
}

pub const IOS_PHONE: Profile = Profile {
    id: "ios-phone",
    bezel: 0.055,
    body_radius: 0.15,
    screen_radius: 0.105,
    depth: 0.085,
    back_color: 0x424b5d,
    buttons: &[
        (Edge::Right, 0.35, 0.3),
        (Edge::Left, 0.48, 0.18),
        (Edge::Left, 0.22, 0.18),
    ],
    camera: Camera {
        width: 0.39,
        height: 0.44,
        inset_x: 0.25,
        inset_y: 0.29,
        lens_radius: 0.068,
        lenses: &[(-0.08, 0.095), (0.08, -0.095)],
        flash: Some((0.085, 0.11)),
    },
};

pub const IOS_TABLET: Profile = Profile {
    id: "ios-tablet",
    bezel: 0.065,
    body_radius: 0.105,
    screen_radius: 0.045,
    depth: 0.055,
    back_color: 0x9ca5af,
    buttons: &[
        (Edge::Top, 0.5, 0.15),
        (Edge::Right, 0.78, 0.13),
        (Edge::Right, 0.58, 0.13),
    ],
    camera: Camera {
        width: 0.19,
        height: 0.19,
        inset_x: 0.15,
        inset_y: 0.15,
        lens_radius: 0.045,
        lenses: &[(0., 0.)],
        flash: None,
    },
};

pub const ANDROID_PHONE: Profile = Profile {
    id: "android-phone",
    bezel: 0.035,
    body_radius: 0.115,
    screen_radius: 0.08,
    depth: 0.085,
    back_color: 0x344449,
    buttons: &[(Edge::Right, 0.2, 0.24), (Edge::Right, 0.65, 0.32)],
    camera: Camera {
        width: 0.24,
        height: 0.47,
        inset_x: 0.18,
        inset_y: 0.29,
        lens_radius: 0.056,
        lenses: &[(0., 0.11), (0., -0.11)],
        flash: Some((0.1, 0.)),
    },
};

pub const ANDROID_TABLET: Profile = Profile {
    id: "android-tablet",
    back_color: 0x697b80,
    ..IOS_TABLET
};

/// `resolveDeviceShape`: tablets by name, else by a wide portrait aspect.
pub fn resolve(platform: &str, name: &str, portrait_aspect: f32) -> Profile {
    let lower = name.to_ascii_lowercase();
    let word = |w: &str| {
        lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| part == w)
    };
    let tablet = word("ipad")
        || word("tablet")
        || (!word("iphone") && !word("phone") && portrait_aspect >= 0.6);
    match (platform == "ios", tablet) {
        (true, true) => IOS_TABLET,
        (true, false) => IOS_PHONE,
        (false, true) => ANDROID_TABLET,
        (false, false) => ANDROID_PHONE,
    }
}

/// `roundedPath` sampled: quadratic corners, `segments` points per corner.
pub fn rounded_outline(width: f32, height: f32, radius: f32, segments: usize) -> Vec<[f32; 2]> {
    let (x, y) = (-width / 2., -height / 2.);
    let r = radius;
    // Each corner: from p0 through control c to p1 (three's quadraticCurveTo).
    let corners = [
        ([x + width - r, y], [x + width, y], [x + width, y + r]),
        (
            [x + width, y + height - r],
            [x + width, y + height],
            [x + width - r, y + height],
        ),
        ([x + r, y + height], [x, y + height], [x, y + height - r]),
        ([x, y + r], [x, y], [x + r, y]),
    ];
    let mut out = Vec::with_capacity(4 * (segments + 1));
    for (p0, c, p1) in corners {
        for i in 0..=segments {
            let t = i as f32 / segments as f32;
            let a = (1. - t) * (1. - t);
            let b = 2. * (1. - t) * t;
            let d = t * t;
            out.push([
                a * p0[0] + b * c[0] + d * p1[0],
                a * p0[1] + b * c[1] + d * p1[1],
            ]);
        }
    }
    out.dedup_by(|a, b| (a[0] - b[0]).abs() < 1e-6 && (a[1] - b[1]).abs() < 1e-6);
    out
}

/// A flat convex shape facing +z at `z` (`ShapeGeometry`), fanned from its centre.
fn flat(outline: &[[f32; 2]], z: f32, facing: f32, material: usize) -> Mesh {
    let mut mesh = Mesh {
        material,
        ..Mesh::default()
    };
    let n = vec3(0., 0., facing);
    mesh.positions.push(vec3(0., 0., z));
    mesh.normals.push(n);
    for p in outline {
        mesh.positions.push(vec3(p[0], p[1], z));
        mesh.normals.push(n);
    }
    let count = outline.len() as u32;
    for i in 0..count {
        let (a, b) = (1 + i, 1 + (i + 1) % count);
        if facing > 0. {
            mesh.indices.extend([0, a, b]);
        } else {
            mesh.indices.extend([0, b, a]);
        }
    }
    mesh.finish()
}

/// Outward miter direction at each outline point.
fn miters(outline: &[[f32; 2]]) -> Vec<[f32; 2]> {
    let n = outline.len();
    (0..n)
        .map(|i| {
            let prev = outline[(i + n - 1) % n];
            let cur = outline[i];
            let next = outline[(i + 1) % n];
            let normal = |a: [f32; 2], b: [f32; 2]| {
                let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
                let l = (dx * dx + dy * dy).sqrt().max(1e-9);
                [dy / l, -dx / l]
            };
            let (a, b) = (normal(prev, cur), normal(cur, next));
            let m = [a[0] + b[0], a[1] + b[1]];
            let dot = (m[0] * a[0] + m[1] * a[1]).max(1e-3);
            [m[0] / dot, m[1] / dot]
        })
        .collect()
}

/// `ExtrudeGeometry` of a convex outline: caps, walls and a rounded bevel, flat-shaded.
fn extrude(
    outline: &[[f32; 2]],
    depth: f32,
    bevel: Option<(f32, f32, usize)>,
    z0: f32,
    material: usize,
) -> Mesh {
    let miter = miters(outline);
    // Rings from the front cap to the back cap: (z, outward offset).
    let mut rings: Vec<(f32, f32)> = Vec::new();
    match bevel {
        Some((size, thickness, segments)) => {
            for b in 0..=segments {
                let t = b as f32 / segments as f32 * std::f32::consts::FRAC_PI_2;
                rings.push((-thickness * t.cos(), size * t.sin()));
            }
            for b in (0..=segments).rev() {
                let t = b as f32 / segments as f32 * std::f32::consts::FRAC_PI_2;
                rings.push((depth + thickness * t.cos(), size * t.sin()));
            }
        }
        None => {
            rings.push((0., 0.));
            rings.push((depth, 0.));
        }
    }
    let ring_point = |ring: (f32, f32), i: usize| {
        let p = outline[i];
        let m = miter[i];
        vec3(p[0] + m[0] * ring.1, p[1] + m[1] * ring.1, z0 + ring.0)
    };
    let mut mesh = Mesh {
        material,
        ..Mesh::default()
    };
    let mut tri = |a: Vec3, b: Vec3, c: Vec3| {
        let n = (b - a).cross(c - a).normalize();
        let base = mesh.positions.len() as u32;
        mesh.positions.extend([a, b, c]);
        mesh.normals.extend([n, n, n]);
        mesh.indices.extend([base, base + 1, base + 2]);
    };
    let n = outline.len();
    for w in rings.windows(2) {
        for i in 0..n {
            let j = (i + 1) % n;
            let (a, b) = (ring_point(w[0], i), ring_point(w[0], j));
            let (c, d) = (ring_point(w[1], i), ring_point(w[1], j));
            // Counter-clockwise outline: outward faces wind a, b, d / a, d, c seen from outside.
            tri(a, b, d);
            tri(a, d, c);
        }
    }
    let front = rings[0];
    let back = rings[rings.len() - 1];
    for i in 1..n - 1 {
        tri(
            ring_point(front, 0),
            ring_point(front, i + 1),
            ring_point(front, i),
        );
        tri(
            ring_point(back, 0),
            ring_point(back, i),
            ring_point(back, i + 1),
        );
    }
    mesh.finish()
}

fn cuboid(center: Vec3, size: Vec3, material: usize) -> Mesh {
    let h = size * 0.5;
    let mut mesh = Mesh {
        material,
        ..Mesh::default()
    };
    let faces = [
        (vec3(1., 0., 0.), vec3(0., 1., 0.), vec3(0., 0., 1.)),
        (vec3(-1., 0., 0.), vec3(0., 0., 1.), vec3(0., 1., 0.)),
        (vec3(0., 1., 0.), vec3(0., 0., 1.), vec3(1., 0., 0.)),
        (vec3(0., -1., 0.), vec3(1., 0., 0.), vec3(0., 0., 1.)),
        (vec3(0., 0., 1.), vec3(1., 0., 0.), vec3(0., 1., 0.)),
        (vec3(0., 0., -1.), vec3(0., 1., 0.), vec3(1., 0., 0.)),
    ];
    for (n, u, v) in faces {
        let base = mesh.positions.len() as u32;
        let scale = |a: Vec3| vec3(a.x * h.x, a.y * h.y, a.z * h.z);
        let c = center + scale(n);
        let (su, sv) = (scale(u), scale(v));
        mesh.positions
            .extend([c - su - sv, c + su - sv, c + su + sv, c - su + sv]);
        mesh.normals.extend([n; 4]);
        mesh.indices
            .extend([base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    mesh.finish()
}

fn cylinder_z(center: Vec3, radius: f32, height: f32, segments: usize, material: usize) -> Mesh {
    let outline: Vec<[f32; 2]> = (0..segments)
        .map(|i| {
            let a = i as f32 / segments as f32 * std::f32::consts::TAU;
            [radius * a.cos(), radius * a.sin()]
        })
        .collect();
    let mut mesh = extrude(&outline, height, None, center.z - height / 2., material);
    for p in &mut mesh.positions {
        p.x += center.x;
        p.y += center.y;
    }
    mesh.finish()
}

fn circle(center: Vec3, radius: f32, segments: usize, facing: f32, material: usize) -> Mesh {
    let outline: Vec<[f32; 2]> = (0..segments)
        .map(|i| {
            let a = i as f32 / segments as f32 * std::f32::consts::TAU;
            [center.x + radius * a.cos(), center.y + radius * a.sin()]
        })
        .collect();
    let mut mesh = flat(&outline, center.z, facing, material);
    mesh.positions[0] = center;
    mesh.finish()
}

/// The built phone: its model and the sizes `fit` and the screen projection use.
pub struct Built {
    pub model: Model,
    pub width: f32,
    pub height: f32,
    pub screen_width: f32,
    pub screen_z: f32,
    /// The screen mesh index in `model.meshes`.
    pub screen_mesh: usize,
}

/// `createPhoneScene`.
pub fn build(aspect: f32, profile: &Profile) -> Built {
    let screen_width = SCREEN_HEIGHT * aspect;
    let width = screen_width + profile.bezel * 2.;
    let height = SCREEN_HEIGHT + profile.bezel * 2.;
    let back_z = 0.01 - profile.depth;
    let mut model = Model::default();
    let mut material = |m: Material| {
        model.materials.push(m);
        model.materials.len() - 1
    };
    let metal = material(Material::standard(0xb5bcc7, 0.88, 0.27));
    let glass = material(Material {
        clearcoat: 1.,
        ..Material::standard(0x141820, 0.15, 0.2)
    });
    let back_material = material(Material::standard(profile.back_color, 0.45, 0.32));
    let lens_material = material(Material {
        clearcoat: 1.,
        ..Material::standard(0x071326, 0.6, 0.12)
    });
    let screen = material(Material::screen(false));
    let flash_material = material(Material::basic(0xf2ead6));
    let _ = srgb_hex;

    let mut meshes = Vec::new();
    meshes.push(extrude(
        &rounded_outline(width, height, profile.body_radius, 12),
        profile.depth,
        Some((0.012, 0.012, 3)),
        0.025 - profile.depth,
        metal,
    ));
    meshes.push(flat(
        &rounded_outline(
            width - 0.014,
            height - 0.014,
            profile.body_radius - 0.01,
            16,
        ),
        0.04,
        1.,
        glass,
    ));
    meshes.push(flat(
        &rounded_outline(
            width - 0.012,
            height - 0.012,
            profile.body_radius - 0.01,
            16,
        ),
        back_z,
        -1.,
        back_material,
    ));
    let screen_mesh = meshes.len();
    meshes.push(flat(
        &rounded_outline(screen_width, SCREEN_HEIGHT, profile.screen_radius, 20),
        0.043,
        1.,
        screen,
    ));
    for &(edge, offset, length) in profile.buttons {
        let size = vec3(
            if edge == Edge::Top { length } else { 0.026 },
            if edge == Edge::Top { 0.026 } else { length },
            profile.depth * 0.65,
        );
        let center = vec3(
            match edge {
                Edge::Top => offset,
                Edge::Left => -(width / 2. + 0.015),
                Edge::Right => width / 2. + 0.015,
            },
            if edge == Edge::Top {
                height / 2. + 0.015
            } else {
                offset
            },
            (0.025 + back_z) / 2.,
        );
        meshes.push(cuboid(center, size, metal));
    }
    // The rear camera group is turned to face -z; positions are mirrored in x.
    let cam = profile.camera;
    let origin = vec3(
        width / 2. - cam.inset_x,
        height / 2. - cam.inset_y,
        back_z + 0.001,
    );
    let rear = |p: Vec3| vec3(origin.x - p.x, origin.y + p.y, origin.z - p.z);
    let mut plate = extrude(
        &rounded_outline(cam.width, cam.height, cam.width.min(cam.height) / 4., 12),
        0.025,
        Some((0.009, 0.007, 2)),
        0.,
        back_material,
    );
    let plate_front = 0.025 + 0.007;
    let ring_depth = 0.025;
    let mut rear_meshes = vec![];
    for &(x, y) in cam.lenses {
        let r = cam.lens_radius;
        rear_meshes.push(cylinder_z(
            vec3(x, y, plate_front + ring_depth / 2. - 0.003),
            r + 0.014,
            0.025,
            32,
            metal,
        ));
        rear_meshes.push(circle(
            vec3(x, y, plate_front + ring_depth - 0.003 + 0.0005),
            r,
            32,
            1.,
            lens_material,
        ));
    }
    if let Some((x, y)) = cam.flash {
        rear_meshes.push(circle(
            vec3(x, y, plate_front + 0.0005),
            0.022,
            20,
            1.,
            flash_material,
        ));
    }
    rear_meshes.insert(0, std::mem::take(&mut plate));
    for mut mesh in rear_meshes {
        for p in &mut mesh.positions {
            *p = rear(*p);
        }
        for n in &mut mesh.normals {
            *n = vec3(-n.x, n.y, -n.z);
        }
        meshes.push(mesh.finish());
    }
    model.meshes = meshes;
    Built {
        model,
        width,
        height,
        screen_width,
        screen_z: 0.043,
        screen_mesh,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_the_phone_at_the_web_size() {
        let built = build(9. / 19.5, &IOS_PHONE);
        let b = built.model.bounds();
        assert!((built.height - 2.31).abs() < 1e-4);
        assert!((b.max.y - b.min.y - 2.31).abs() < 0.05, "{b:?}");
        assert!(built.model.meshes[built.screen_mesh].bounds.size().y > 2.19);
    }

    #[test]
    fn picks_profiles_like_resolve_device_shape() {
        assert_eq!(
            resolve("ios", "iPad Pro 11-inch (M5)", 0.7).id,
            "ios-tablet"
        );
        assert_eq!(resolve("android", "t3-pixel", 0.45).id, "android-phone");
        assert_eq!(
            resolve("android", "Pixel Tablet", 0.45).id,
            "android-tablet"
        );
        assert_eq!(resolve("ios", "iPhone 18 Pro", 0.46).id, "ios-phone");
    }
}
