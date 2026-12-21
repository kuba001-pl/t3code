//! Meshes, materials and textures as the renderer takes them: positions already in the phone's
//! own (`orientation` group) space, colours in linear light.

use crate::math::{Box3, Vec3};

/// RGBA8 levels, largest first, each half the one before (`generateMipmaps`).
#[derive(Clone, Debug)]
pub struct Texture {
    pub levels: Vec<Level>,
    /// `RepeatWrapping`; otherwise `ClampToEdgeWrapping`.
    pub repeat: bool,
}

#[derive(Clone, Debug)]
pub struct Level {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<[u8; 4]>,
}

impl Texture {
    pub fn new(width: u32, height: u32, rgba: Vec<[u8; 4]>, repeat: bool) -> Self {
        let mut levels = vec![Level {
            width,
            height,
            rgba,
        }];
        while let Some(last) = levels.last() {
            if last.width <= 1 && last.height <= 1 {
                break;
            }
            let (w, h) = ((last.width / 2).max(1), (last.height / 2).max(1));
            let mut next = Vec::with_capacity((w * h) as usize);
            for y in 0..h {
                for x in 0..w {
                    let mut sum = [0u32; 4];
                    for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                        let sx = (x * 2 + dx).min(last.width - 1);
                        let sy = (y * 2 + dy).min(last.height - 1);
                        let p = last.rgba[(sy * last.width + sx) as usize];
                        for c in 0..4 {
                            sum[c] += u32::from(p[c]);
                        }
                    }
                    next.push(sum.map(|s| (s / 4) as u8));
                }
            }
            levels.push(Level {
                width: w,
                height: h,
                rgba: next,
            });
        }
        Self { levels, repeat }
    }
}

/// A texture slot: the texture and which UV set reads it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TexRef {
    pub texture: usize,
    pub uv1: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shading {
    /// `MeshStandardMaterial` / `MeshPhysicalMaterial`.
    Lit,
    /// `MeshBasicMaterial` with a colour.
    Basic,
    /// The live screen (`MeshBasicMaterial({ map: frame, toneMapped: false })`).
    Screen,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Material {
    /// Linear RGBA.
    pub color: [f32; 4],
    pub color_map: Option<TexRef>,
    pub metalness: f32,
    pub roughness: f32,
    /// glTF: G is roughness, B metalness.
    pub metal_rough_map: Option<TexRef>,
    pub clearcoat: f32,
    pub clearcoat_roughness: f32,
    pub blend: bool,
    pub double_sided: bool,
    pub shading: Shading,
}

impl Material {
    pub fn standard(srgb: u32, metalness: f32, roughness: f32) -> Self {
        Self {
            color: srgb_hex(srgb),
            color_map: None,
            metalness,
            roughness,
            metal_rough_map: None,
            clearcoat: 0.,
            clearcoat_roughness: 0.,
            blend: false,
            double_sided: false,
            shading: Shading::Lit,
        }
    }
    pub fn basic(srgb: u32) -> Self {
        Self {
            shading: Shading::Basic,
            ..Self::standard(srgb, 0., 1.)
        }
    }
    pub fn screen(double_sided: bool) -> Self {
        Self {
            shading: Shading::Screen,
            double_sided,
            ..Self::standard(0xffffff, 0., 1.)
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Mesh {
    pub positions: Vec<Vec3>,
    pub normals: Vec<Vec3>,
    pub uv0: Vec<[f32; 2]>,
    pub uv1: Vec<[f32; 2]>,
    /// Linear RGBA vertex colours (`COLOR_0`), multiplied into the material colour.
    pub colors: Vec<[f32; 4]>,
    pub indices: Vec<u32>,
    pub material: usize,
    /// The bounds `Box3.setFromObject` takes for this mesh.
    pub bounds: Box3,
}

impl Mesh {
    pub fn finish(mut self) -> Self {
        let mut bounds = Box3::EMPTY;
        for p in &self.positions {
            bounds.add(*p);
        }
        self.bounds = bounds;
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    pub meshes: Vec<Mesh>,
    pub materials: Vec<Material>,
    pub textures: Vec<Texture>,
}

impl Model {
    pub fn bounds(&self) -> Box3 {
        let mut b = Box3::EMPTY;
        for m in &self.meshes {
            b.union(&m.bounds);
        }
        b
    }
    /// Appends `other`'s meshes (an accessory) with their materials and textures.
    pub fn extend(&mut self, other: &Model) {
        let (m0, t0) = (self.materials.len(), self.textures.len());
        self.textures.extend(other.textures.iter().cloned());
        self.materials.extend(other.materials.iter().map(|m| {
            let mut m = m.clone();
            for t in [&mut m.color_map, &mut m.metal_rough_map]
                .into_iter()
                .flatten()
            {
                t.texture += t0;
            }
            m
        }));
        self.meshes.extend(other.meshes.iter().map(|mesh| {
            let mut mesh = mesh.clone();
            mesh.material += m0;
            mesh
        }));
    }
}

/// sRGB 0..1 to linear (three's `SRGBToLinear`).
pub fn srgb_to_linear(c: f32) -> f32 {
    if c < 0.04045 {
        c * 0.077_399_38
    } else {
        (c * 0.947_867_3 + 0.052_132_7).powf(2.4)
    }
}

pub fn linear_to_srgb(c: f32) -> f32 {
    if c < 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(0.41666) - 0.055
    }
}

/// A `0xrrggbb` colour as three.js reads it under colour management: linear RGB.
pub fn srgb_hex(hex: u32) -> [f32; 4] {
    let c = |shift: u32| srgb_to_linear(((hex >> shift) & 0xff) as f32 / 255.);
    [c(16), c(8), c(0), 1.]
}
