//! A software rasterizer for the phone, lit like `phoneViewer.ts` sets up three.js: one ambient
//! and three directional lights, three's physical BRDF (GGX, Smith, Schlick, clearcoat), no tone
//! mapping, sRGB output, blending in the encoded framebuffer as WebGL does.
//!
//! The screen is not baked in. Each pixel keeps `out = frame(uv) * m + c`, so a new device frame
//! only re-samples the screen ([`compose`]); the phone is rasterized again only when its pose,
//! size or model changes.

use std::sync::Arc;

use rayon::prelude::*;

use crate::math::{Mat4, Quat, Vec3, vec3};
use crate::model::{Material, Model, Shading, Texture, linear_to_srgb, srgb_to_linear};

/// How the live frame maps onto screen meshes (`phoneDisplayLayout` + `updateDisplayUv`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayMap {
    pub width: f32,
    pub height: f32,
    pub raw_landscape: bool,
    pub rotation: f32,
}

impl DisplayMap {
    /// The frame's u, v (v up) at a point of the screen in the phone's own space.
    pub fn uv(&self, x: f32, y: f32) -> [f32; 2] {
        let u = (x + self.width / 2.) / self.width;
        let v = (y + self.height / 2.) / self.height;
        if self.raw_landscape {
            if self.rotation > 0. {
                [1. - v, u]
            } else {
                [v, 1. - u]
            }
        } else {
            [u, v]
        }
    }
}

#[derive(Clone)]
pub struct Job {
    /// The phone, with any accessory merged in ([`Model::extend`]).
    pub model: Arc<Model>,
    /// The phone's world transform (`root.quaternion` then `orientation.rotation.z`).
    pub transform: Mat4,
    pub camera: Vec3,
    /// Vertical field of view in degrees.
    pub fov: f32,
    pub width: u32,
    pub height: u32,
    /// Supersampling per axis.
    pub samples: u32,
    pub display: DisplayMap,
    /// sRGB 0..1.
    pub background: [f32; 3],
    pub foreground: [f32; 3],
    /// The panel's pixels per CSS pixel, for the shadow's CSS sizes.
    pub scale: f32,
}

/// A rendered phone at the output size, waiting for screen frames.
pub struct Rendered {
    pub width: u32,
    pub height: u32,
    /// Per pixel: how much of the frame shows (0 where no screen).
    pub m: Vec<f32>,
    /// Per pixel: sRGB 0..1 that is added.
    pub c: Vec<[f32; 3]>,
    pub uv: Vec<[f32; 2]>,
}

struct Light {
    dir: Vec3,
    color: Vec3,
}

fn lights() -> [Light; 3] {
    let hex = |h: u32, i: f32| {
        let c = crate::model::srgb_hex(h);
        vec3(c[0] * i, c[1] * i, c[2] * i)
    };
    [
        Light {
            dir: vec3(-3., 4., 5.).normalize(),
            color: hex(0xe4edff, 5.),
        },
        Light {
            dir: vec3(3., 1., -3.).normalize(),
            color: hex(0xffffff, 4.),
        },
        Light {
            dir: vec3(-2., -2., -4.).normalize(),
            color: hex(0x9facd4, 2.),
        },
    ]
}

const AMBIENT: f32 = 2.4;
const RECIPROCAL_PI: f32 = std::f32::consts::FRAC_1_PI;

fn f_schlick(f0: Vec3, f90: f32, dot_vh: f32) -> Vec3 {
    let fresnel = ((-5.55473 * dot_vh - 6.98316) * dot_vh).exp2();
    f0 * (1. - fresnel) + vec3(f90, f90, f90) * fresnel
}

fn brdf_ggx(l: Vec3, v: Vec3, n: Vec3, f0: Vec3, roughness: f32) -> Vec3 {
    let alpha = roughness * roughness;
    let h = (l + v).normalize();
    let dot_nl = n.dot(l).clamp(0., 1.);
    let dot_nv = n.dot(v).clamp(0., 1.);
    let dot_nh = n.dot(h).clamp(0., 1.);
    let dot_vh = v.dot(h).clamp(0., 1.);
    let f = f_schlick(f0, 1., dot_vh);
    let a2 = alpha * alpha;
    let gv = dot_nl * (a2 + (1. - a2) * dot_nv * dot_nv).sqrt();
    let gl = dot_nv * (a2 + (1. - a2) * dot_nl * dot_nl).sqrt();
    let vis = 0.5 / (gv + gl).max(1e-6);
    let denom = dot_nh * dot_nh * (a2 - 1.) + 1.;
    let d = RECIPROCAL_PI * a2 / (denom * denom);
    f * (vis * d)
}

struct Surface {
    albedo: Vec3,
    metalness: f32,
    roughness: f32,
}

/// three's `MeshPhysicalMaterial` lighting, linear RGB out.
fn shade(s: &Surface, m: &Material, n: Vec3, v: Vec3, lights: &[Light; 3]) -> Vec3 {
    let diffuse = s.albedo * (1. - s.metalness);
    let f0 = vec3(0.04, 0.04, 0.04).lerp(s.albedo, s.metalness);
    let roughness = s.roughness.clamp(0.0525, 1.);
    let mut out = diffuse * (AMBIENT * RECIPROCAL_PI);
    let mut coat = Vec3::ZERO;
    let cc_rough = m.clearcoat_roughness.clamp(0.0525, 1.);
    for light in lights {
        let dot_nl = n.dot(light.dir).clamp(0., 1.);
        if dot_nl <= 0. {
            continue;
        }
        let irradiance = light.color * dot_nl;
        let spec = brdf_ggx(light.dir, v, n, f0, roughness);
        out += vec3(
            irradiance.x * (diffuse.x * RECIPROCAL_PI + spec.x),
            irradiance.y * (diffuse.y * RECIPROCAL_PI + spec.y),
            irradiance.z * (diffuse.z * RECIPROCAL_PI + spec.z),
        );
        if m.clearcoat > 0. {
            let cs = brdf_ggx(light.dir, v, n, vec3(0.04, 0.04, 0.04), cc_rough);
            coat += vec3(
                irradiance.x * cs.x,
                irradiance.y * cs.y,
                irradiance.z * cs.z,
            );
        }
    }
    if m.clearcoat > 0. {
        let fcc = f_schlick(vec3(0.04, 0.04, 0.04), 1., n.dot(v).clamp(0., 1.));
        out = vec3(
            out.x * (1. - m.clearcoat * fcc.x),
            out.y * (1. - m.clearcoat * fcc.y),
            out.z * (1. - m.clearcoat * fcc.z),
        ) + coat * m.clearcoat;
    }
    out
}

fn sample(texture: &Texture, uv: [f32; 2], lod: f32) -> [f32; 4] {
    let level = (lod.max(0.).round() as usize).min(texture.levels.len() - 1);
    let l = &texture.levels[level];
    let wrap = |t: f32| {
        if texture.repeat {
            t - t.floor()
        } else {
            t.clamp(0., 1.)
        }
    };
    // glTF UVs have v down from the top of the image (three sets flipY false for GLTF).
    let x = wrap(uv[0]) * l.width as f32 - 0.5;
    let y = wrap(uv[1]) * l.height as f32 - 0.5;
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let at = |xi: f32, yi: f32| {
        let (w, h) = (l.width as i64, l.height as i64);
        let (mut xi, mut yi) = (xi as i64, yi as i64);
        if texture.repeat {
            xi = xi.rem_euclid(w);
            yi = yi.rem_euclid(h);
        } else {
            xi = xi.clamp(0, w - 1);
            yi = yi.clamp(0, h - 1);
        }
        l.rgba[(yi * w + xi) as usize]
    };
    let (a, b, c, d) = (
        at(x0, y0),
        at(x0 + 1., y0),
        at(x0, y0 + 1.),
        at(x0 + 1., y0 + 1.),
    );
    let mut out = [0.; 4];
    for i in 0..4 {
        let top = f32::from(a[i]) * (1. - fx) + f32::from(b[i]) * fx;
        let bottom = f32::from(c[i]) * (1. - fx) + f32::from(d[i]) * fx;
        out[i] = (top * (1. - fy) + bottom * fy) / 255.;
    }
    out
}

/// One transformed vertex.
#[derive(Clone, Copy, Default)]
struct Vert {
    /// Pixel position, and 1/w.
    sx: f32,
    sy: f32,
    inv_w: f32,
    world: Vec3,
    normal: Vec3,
    uv0: [f32; 2],
    uv1: [f32; 2],
    color: [f32; 4],
    screen_uv: [f32; 2],
}

struct Tri {
    v: [u32; 3],
    material: u32,
    /// Twice the signed pixel area; positive is counter-clockwise on screen (front facing).
    area: f32,
    lod: f32,
    min_y: i32,
    max_y: i32,
}

struct Prepared<'a> {
    verts: Vec<Vert>,
    tris: Vec<Tri>,
    opaque: Vec<u32>,
    transparent: Vec<u32>,
    materials: Vec<&'a Material>,
    textures: Vec<&'a Texture>,
}

fn prepare<'a>(job: &Job, model: &'a Model, width: f32, height: f32) -> Prepared<'a> {
    let f = 1. / (job.fov.to_radians() / 2.).tan();
    let aspect = width / height;
    let mut verts = Vec::new();
    let mut tris = Vec::new();
    let materials: Vec<&Material> = model.materials.iter().collect();
    let textures: Vec<&Texture> = model.textures.iter().collect();
    let normal_matrix = job.transform;
    {
        for mesh in &model.meshes {
            let base = verts.len() as u32;
            let material = model.materials[mesh.material].clone();
            let is_screen = material.shading == Shading::Screen;
            for (i, p) in mesh.positions.iter().enumerate() {
                let world = job.transform.point(*p);
                let view = world - job.camera;
                let w = -view.z;
                let inv_w = if w > 1e-4 { 1. / w } else { 0. };
                let ndc_x = f / aspect * view.x * inv_w;
                let ndc_y = f * view.y * inv_w;
                verts.push(Vert {
                    sx: (ndc_x + 1.) / 2. * width,
                    sy: (1. - ndc_y) / 2. * height,
                    inv_w,
                    world,
                    normal: mesh
                        .normals
                        .get(i)
                        .map_or(vec3(0., 0., 1.), |n| normal_matrix.vector(*n).normalize()),
                    uv0: mesh.uv0.get(i).copied().unwrap_or_default(),
                    uv1: mesh.uv1.get(i).copied().unwrap_or_default(),
                    color: mesh.colors.get(i).copied().unwrap_or([1.; 4]),
                    screen_uv: if is_screen {
                        job.display.uv(p.x, p.y)
                    } else {
                        [0.; 2]
                    },
                });
            }
            let texture_size = material
                .color_map
                .or(material.metal_rough_map)
                .and_then(|t| model.textures.get(t.texture))
                .map(|t| (t.levels[0].width as f32, t.levels[0].height as f32, t));
            let uv1 = material.color_map.is_some_and(|t| t.uv1);
            for t in mesh.indices.as_chunks::<3>().0 {
                let v = [base + t[0], base + t[1], base + t[2]];
                let (a, b, c) = (
                    verts[v[0] as usize],
                    verts[v[1] as usize],
                    verts[v[2] as usize],
                );
                if a.inv_w == 0. || b.inv_w == 0. || c.inv_w == 0. {
                    continue;
                }
                // Screen y grows down, so counter-clockwise on screen is a negative cross.
                let area = -((b.sx - a.sx) * (c.sy - a.sy) - (b.sy - a.sy) * (c.sx - a.sx));
                if area.abs() < 1e-9 {
                    continue;
                }
                if area < 0. && !material.double_sided {
                    continue;
                }
                let lod = texture_size.map_or(0., |(tw, th, _)| {
                    let (ua, ub, uc) = if uv1 {
                        (a.uv1, b.uv1, c.uv1)
                    } else {
                        (a.uv0, b.uv0, c.uv0)
                    };
                    let uv_area = ((ub[0] - ua[0]) * (uc[1] - ua[1])
                        - (ub[1] - ua[1]) * (uc[0] - ua[0]))
                        .abs()
                        * tw
                        * th;
                    0.5 * (uv_area / area.abs().max(1e-6)).max(1e-6).log2()
                });
                let min_y = a.sy.min(b.sy).min(c.sy).floor() as i32;
                let max_y = a.sy.max(b.sy).max(c.sy).ceil() as i32;
                if max_y < 0 || min_y >= height as i32 {
                    continue;
                }
                tris.push(Tri {
                    v,
                    material: mesh.material as u32,
                    area,
                    lod,
                    min_y,
                    max_y,
                });
            }
        }
    }
    let mut opaque = Vec::new();
    let mut transparent = Vec::new();
    for (i, t) in tris.iter().enumerate() {
        if materials[t.material as usize].blend {
            transparent.push(i as u32);
        } else {
            opaque.push(i as u32);
        }
    }
    Prepared {
        verts,
        tris,
        opaque,
        transparent,
        materials,
        textures,
    }
}

/// Barycentric weights (perspective-correct) of pixel centre `x, y` in `t`, or `None` outside.
fn weights(p: &Prepared, t: &Tri, x: f32, y: f32) -> Option<([f32; 3], f32)> {
    let [a, b, c] = t.v.map(|i| &p.verts[i as usize]);
    let edge =
        |p0: &Vert, p1: &Vert| -((p1.sx - p0.sx) * (y - p0.sy) - (p1.sy - p0.sy) * (x - p0.sx));
    let w0 = edge(b, c) / t.area;
    let w1 = edge(c, a) / t.area;
    let w2 = edge(a, b) / t.area;
    if w0 < 0. || w1 < 0. || w2 < 0. {
        return None;
    }
    let inv_w = w0 * a.inv_w + w1 * b.inv_w + w2 * c.inv_w;
    if inv_w <= 0. {
        return None;
    }
    let k = 1. / inv_w;
    Some((
        [w0 * a.inv_w * k, w1 * b.inv_w * k, w2 * c.inv_w * k],
        inv_w,
    ))
}

fn lerp3(w: [f32; 3], a: Vec3, b: Vec3, c: Vec3) -> Vec3 {
    a * w[0] + b * w[1] + c * w[2]
}

fn lerp2(w: [f32; 3], a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> [f32; 2] {
    [
        a[0] * w[0] + b[0] * w[1] + c[0] * w[2],
        a[1] * w[0] + b[1] * w[1] + c[1] * w[2],
    ]
}

/// What a fragment draws: an sRGB colour with alpha, or the live screen.
enum Fragment {
    Color([f32; 3], f32),
    Screen([f32; 2]),
}

fn fragment(p: &Prepared, job: &Job, lights: &[Light; 3], t: &Tri, w: [f32; 3]) -> Fragment {
    let [a, b, c] = t.v.map(|i| &p.verts[i as usize]);
    let material = p.materials[t.material as usize];
    match material.shading {
        Shading::Screen => {
            return Fragment::Screen(lerp2(w, a.screen_uv, b.screen_uv, c.screen_uv));
        }
        Shading::Basic => {
            let col = material.color;
            return Fragment::Color(
                [
                    linear_to_srgb(col[0]),
                    linear_to_srgb(col[1]),
                    linear_to_srgb(col[2]),
                ],
                col[3],
            );
        }
        Shading::Lit => {}
    }
    let mut albedo = vec3(material.color[0], material.color[1], material.color[2]);
    let mut alpha = material.color[3];
    let vc = [0, 1, 2, 3].map(|i| a.color[i] * w[0] + b.color[i] * w[1] + c.color[i] * w[2]);
    albedo = vec3(albedo.x * vc[0], albedo.y * vc[1], albedo.z * vc[2]);
    alpha *= vc[3];
    let uv0 = lerp2(w, a.uv0, b.uv0, c.uv0);
    let uv1 = lerp2(w, a.uv1, b.uv1, c.uv1);
    let (mut metalness, mut roughness) = (material.metalness, material.roughness);
    if let Some(map) = material.color_map
        && let Some(texture) = p.textures.get(map.texture)
    {
        let s = sample(texture, if map.uv1 { uv1 } else { uv0 }, t.lod);
        albedo = vec3(
            albedo.x * srgb_to_linear(s[0]),
            albedo.y * srgb_to_linear(s[1]),
            albedo.z * srgb_to_linear(s[2]),
        );
        alpha *= s[3];
    }
    if let Some(map) = material.metal_rough_map
        && let Some(texture) = p.textures.get(map.texture)
    {
        let s = sample(texture, if map.uv1 { uv1 } else { uv0 }, t.lod);
        roughness *= s[1];
        metalness *= s[2];
    }
    let world = lerp3(w, a.world, b.world, c.world);
    let mut n = lerp3(w, a.normal, b.normal, c.normal).normalize();
    // `faceDirection`: the back of a double-sided face is lit from behind.
    if t.area < 0. {
        n = -n;
    }
    let v = (job.camera - world).normalize();
    let lit = shade(
        &Surface {
            albedo,
            metalness,
            roughness,
        },
        material,
        n,
        v,
        lights,
    );
    Fragment::Color(
        [
            linear_to_srgb(lit.x.clamp(0., 1.)),
            linear_to_srgb(lit.y.clamp(0., 1.)),
            linear_to_srgb(lit.z.clamp(0., 1.)),
        ],
        alpha,
    )
}

/// The shadow under the phone (`bg-foreground/10 blur-xl`, `h-5 w-2/5`, `bottom-[6%]`).
fn background(job: &Job, x: f32, y: f32, width: f32, height: f32, ss: f32) -> [f32; 3] {
    let scale = job.scale * ss;
    let sigma = 24. * scale;
    let (w, h) = (width * 0.4, 20. * scale);
    let x0 = (width - w) / 2.;
    let y1 = height - height * 0.06;
    let y0 = y1 - h;
    let erf_cov = |p: f32, a: f32, b: f32| {
        let k = 1. / (sigma * std::f32::consts::SQRT_2);
        0.5 * (erf((b - p) * k) - erf((a - p) * k))
    };
    let coverage = erf_cov(x, x0, x0 + w) * erf_cov(y, y0, y1) * 0.1;
    let (bg, fg) = (job.background, job.foreground);
    [0, 1, 2].map(|i| bg[i] + (fg[i] - bg[i]) * coverage)
}

fn erf(x: f32) -> f32 {
    // Abramowitz and Stegun 7.1.26.
    let t = 1. / (1. + 0.3275911 * x.abs());
    let y = 1.
        - (((((1.061_405_4 * t - 1.453_152_1) * t) + 1.421_413_8) * t - 0.284_496_72) * t
            + 0.254_829_6)
            * t
            * (-x * x).exp();
    y.copysign(x)
}

const BAND: usize = 16;

/// Renders the phone; frames are added later with [`compose`].
pub fn render(job: &Job) -> Rendered {
    let ss = job.samples.max(1);
    let (width, height) = (job.width * ss, job.height * ss);
    let prepared = prepare(job, &job.model, width as f32, height as f32);
    let lights = lights();
    let (w, h) = (width as usize, height as usize);
    let bands = h.div_ceil(BAND);
    // Bin triangles by band.
    let bin = |list: &[u32]| {
        let mut bins: Vec<Vec<u32>> = vec![Vec::new(); bands];
        for &i in list {
            let t = &prepared.tris[i as usize];
            let first = (t.min_y.max(0) as usize) / BAND;
            let last = ((t.max_y.max(0) as usize).min(h - 1)) / BAND;
            for band in bins.iter_mut().take(last + 1).skip(first) {
                band.push(i);
            }
        }
        bins
    };
    let opaque_bins = bin(&prepared.opaque);
    let transparent_bins = bin(&prepared.transparent);

    let mut m = vec![0f32; w * h];
    let mut c = vec![[0f32; 3]; w * h];
    let mut uv = vec![[0f32; 2]; w * h];
    m.par_chunks_mut(w * BAND)
        .zip(c.par_chunks_mut(w * BAND))
        .zip(uv.par_chunks_mut(w * BAND))
        .enumerate()
        .for_each(|(band, ((m, c), uv))| {
            let y0 = band * BAND;
            let rows = m.len() / w;
            let mut depth = vec![0f32; w * rows];
            let mut ids = vec![u32::MAX; w * rows];
            for &i in &opaque_bins[band] {
                let t = &prepared.tris[i as usize];
                raster(&prepared, t, y0, rows, w, |x, row, _, inv_w| {
                    let at = row * w + x;
                    if inv_w > depth[at] {
                        depth[at] = inv_w;
                        ids[at] = i;
                    }
                });
            }
            for row in 0..rows {
                for x in 0..w {
                    let at = row * w + x;
                    let (px, py) = (x as f32 + 0.5, (y0 + row) as f32 + 0.5);
                    c[at] = background(job, px, py, w as f32, h as f32, ss as f32);
                    let id = ids[at];
                    if id == u32::MAX {
                        continue;
                    }
                    let t = &prepared.tris[id as usize];
                    let Some((weights, _)) = weights(&prepared, t, px, py) else {
                        continue;
                    };
                    match fragment(&prepared, job, &lights, t, weights) {
                        Fragment::Screen(s) => {
                            m[at] = 1.;
                            c[at] = [0.; 3];
                            uv[at] = s;
                        }
                        Fragment::Color(color, _) => c[at] = color,
                    }
                }
            }
            for &i in &transparent_bins[band] {
                let t = &prepared.tris[i as usize];
                raster(&prepared, t, y0, rows, w, |x, row, weights, inv_w| {
                    let at = row * w + x;
                    if inv_w <= depth[at] {
                        return;
                    }
                    depth[at] = inv_w;
                    match fragment(&prepared, job, &lights, t, weights) {
                        Fragment::Color(color, a) => {
                            m[at] *= 1. - a;
                            for k in 0..3 {
                                c[at][k] = c[at][k] * (1. - a) + color[k] * a;
                            }
                        }
                        Fragment::Screen(s) => {
                            m[at] = 1.;
                            c[at] = [0.; 3];
                            uv[at] = s;
                        }
                    }
                });
            }
        });
    if ss == 1 {
        return Rendered {
            width: job.width,
            height: job.height,
            m,
            c,
            uv,
        };
    }
    let (ow, oh) = (job.width as usize, job.height as usize);
    let n = (ss * ss) as f32;
    let s = ss as usize;
    let mut om = vec![0f32; ow * oh];
    let mut oc = vec![[0f32; 3]; ow * oh];
    let mut ouv = vec![[0f32; 2]; ow * oh];
    om.par_chunks_mut(ow)
        .zip(oc.par_chunks_mut(ow))
        .zip(ouv.par_chunks_mut(ow))
        .enumerate()
        .for_each(|(y, ((om, oc), ouv))| {
            for x in 0..ow {
                let (mut sm, mut sc, mut suv) = (0., [0.; 3], [0.; 2]);
                for dy in 0..s {
                    for dx in 0..s {
                        let at = (y * s + dy) * w + x * s + dx;
                        sm += m[at];
                        for k in 0..3 {
                            sc[k] += c[at][k];
                        }
                        suv[0] += uv[at][0] * m[at];
                        suv[1] += uv[at][1] * m[at];
                    }
                }
                om[x] = sm / n;
                oc[x] = sc.map(|v| v / n);
                ouv[x] = if sm > 0. {
                    [suv[0] / sm, suv[1] / sm]
                } else {
                    [0.; 2]
                };
            }
        });
    Rendered {
        width: job.width,
        height: job.height,
        m: om,
        c: oc,
        uv: ouv,
    }
}

/// Calls `plot(x, row, weights, inv_w)` for each pixel centre of `t` in rows `y0..y0 + rows`.
fn raster(
    p: &Prepared,
    t: &Tri,
    y0: usize,
    rows: usize,
    w: usize,
    mut plot: impl FnMut(usize, usize, [f32; 3], f32),
) {
    let [a, b, c] = t.v.map(|i| &p.verts[i as usize]);
    let ys = (t.min_y.max(y0 as i32) as usize).max(y0);
    let ye = (t.max_y.max(0) as usize).min(y0 + rows - 1);
    let min_x = a.sx.min(b.sx).min(c.sx).floor().max(0.) as usize;
    let max_x = (a.sx.max(b.sx).max(c.sx).ceil().max(0.) as usize).min(w - 1);
    if min_x > max_x {
        return;
    }
    for y in ys..=ye {
        let py = y as f32 + 0.5;
        // The span of x where all three edges are inside on this row.
        let mut lo = min_x as f32 + 0.5;
        let mut hi = max_x as f32 + 0.5;
        for (p0, p1) in [(b, c), (c, a), (a, b)] {
            // edge(x) = -((p1.sx - p0.sx) * (py - p0.sy) - (p1.sy - p0.sy) * (x - p0.sx)) / area >= 0
            let ky = (p1.sy - p0.sy) / t.area;
            let k0 = -((p1.sx - p0.sx) * (py - p0.sy)) / t.area - ky * p0.sx;
            // value(x) = k0 + ky * x
            if ky.abs() < 1e-12 {
                if k0 < 0. {
                    lo = f32::INFINITY;
                }
            } else {
                let root = -k0 / ky;
                if ky > 0. {
                    lo = lo.max(root);
                } else {
                    hi = hi.min(root);
                }
            }
        }
        if lo > hi {
            continue;
        }
        let xs = ((lo - 0.5).ceil().max(min_x as f32)) as usize;
        let xe = ((hi - 0.5).floor().min(max_x as f32)) as usize;
        for x in xs..=xe.min(w - 1) {
            if let Some((weights, inv_w)) = weights(p, t, x as f32 + 0.5, py) {
                plot(x, y - y0, weights, inv_w);
            }
        }
    }
}

/// Draws `frame` (BGRA, `fw` x `fh`) into the rendered phone; BGRA out.
pub fn compose(r: &Rendered, frame: Option<(&[u8], u32, u32)>) -> Vec<u8> {
    let mut out = vec![0u8; (r.width * r.height * 4) as usize];
    out.par_chunks_mut(r.width as usize * 4)
        .enumerate()
        .for_each(|(y, row)| {
            for x in 0..r.width as usize {
                let at = y * r.width as usize + x;
                let mut color = r.c[at];
                let m = r.m[at];
                if m > 0. {
                    let s = frame.map_or([0.; 3], |(bgra, fw, fh)| {
                        frame_sample(bgra, fw, fh, r.uv[at])
                    });
                    for k in 0..3 {
                        color[k] += s[k] * m;
                    }
                }
                let o = x * 4;
                row[o] = (color[2].clamp(0., 1.) * 255. + 0.5) as u8;
                row[o + 1] = (color[1].clamp(0., 1.) * 255. + 0.5) as u8;
                row[o + 2] = (color[0].clamp(0., 1.) * 255. + 0.5) as u8;
                row[o + 3] = 255;
            }
        });
    out
}

/// Bilinear RGB of a BGRA frame at `uv` (v up, as `CanvasTexture` with `flipY`).
fn frame_sample(bgra: &[u8], fw: u32, fh: u32, uv: [f32; 2]) -> [f32; 3] {
    if fw == 0 || fh == 0 || bgra.len() < (fw * fh * 4) as usize {
        return [0.; 3];
    }
    let x = uv[0].clamp(0., 1.) * fw as f32 - 0.5;
    let y = (1. - uv[1].clamp(0., 1.)) * fh as f32 - 0.5;
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let px = |xi: f32, yi: f32| {
        let xi = (xi as i64).clamp(0, i64::from(fw) - 1) as usize;
        let yi = (yi as i64).clamp(0, i64::from(fh) - 1) as usize;
        let o = (yi * fw as usize + xi) * 4;
        [bgra[o + 2], bgra[o + 1], bgra[o]]
    };
    let (a, b, c, d) = (
        px(x0, y0),
        px(x0 + 1., y0),
        px(x0, y0 + 1.),
        px(x0 + 1., y0 + 1.),
    );
    [0, 1, 2].map(|i| {
        let top = f32::from(a[i]) * (1. - fx) + f32::from(b[i]) * fx;
        let bottom = f32::from(c[i]) * (1. - fx) + f32::from(d[i]) * fx;
        (top * (1. - fy) + bottom * fy) / 255.
    })
}

/// The phone's world transform for a root rotation and an orientation turn about z.
pub fn transform(rotation: Quat, orientation: f32) -> Mat4 {
    Mat4::rotation(rotation).mul(&Mat4::rotation_z(orientation))
}
