//! Binary glTF, the subset T3's device models use (`GLTFLoader` for them): triangle lists,
//! POSITION / NORMAL / COLOR_0 / TEXCOORD_0..1, metallic-roughness materials with
//! `KHR_materials_clearcoat`, and WebP textures (`EXT_texture_webp`).

use serde_json::Value;

use crate::math::{Mat4, Quat, Vec3, vec3};
use crate::model::{Material, Mesh, Model, Shading, TexRef, Texture};

/// The node name of the live screen's placeholder mesh.
pub const SCREEN_NODE: &str = "device-screen";

#[derive(Debug)]
pub struct GlbError(pub String);

impl std::fmt::Display for GlbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn err(text: impl Into<String>) -> GlbError {
    GlbError(text.into())
}

struct Doc<'a> {
    json: Value,
    bin: &'a [u8],
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

impl<'a> Doc<'a> {
    fn parse(data: &'a [u8]) -> Result<Self, GlbError> {
        if data.get(0..4) != Some(b"glTF") {
            return Err(err("not a GLB"));
        }
        let mut at = 12;
        let mut json = None;
        let mut bin: &[u8] = &[];
        while let (Some(len), Some(kind)) = (u32_at(data, at), u32_at(data, at + 4)) {
            let start = at + 8;
            let end = start + len as usize;
            let chunk = data.get(start..end).ok_or_else(|| err("truncated chunk"))?;
            match kind {
                0x4E4F534A => {
                    json = Some(serde_json::from_slice(chunk).map_err(|e| err(e.to_string()))?);
                }
                0x004E4942 => bin = chunk,
                _ => {}
            }
            at = end;
        }
        Ok(Self {
            json: json.ok_or_else(|| err("no JSON chunk"))?,
            bin,
        })
    }

    fn get(&self, kind: &str, index: usize) -> Option<&Value> {
        self.json.get(kind)?.get(index)
    }

    fn view(&self, index: usize) -> Result<(&'a [u8], usize), GlbError> {
        let view = self
            .get("bufferViews", index)
            .ok_or_else(|| err("missing bufferView"))?;
        let offset = num(view, "byteOffset").unwrap_or(0.) as usize;
        let length = num(view, "byteLength").unwrap_or(0.) as usize;
        let stride = num(view, "byteStride").unwrap_or(0.) as usize;
        let bytes = self
            .bin
            .get(offset..offset + length)
            .ok_or_else(|| err("bufferView out of range"))?;
        Ok((bytes, stride))
    }

    /// An accessor's elements as floats (normalized integers scaled to 0..1).
    fn floats(&self, index: usize) -> Result<(Vec<f32>, usize), GlbError> {
        let acc = self
            .get("accessors", index)
            .ok_or_else(|| err("missing accessor"))?;
        let count = num(acc, "count").unwrap_or(0.) as usize;
        let comps = match acc.get("type").and_then(Value::as_str) {
            Some("SCALAR") => 1,
            Some("VEC2") => 2,
            Some("VEC3") => 3,
            Some("VEC4") => 4,
            _ => return Err(err("unsupported accessor type")),
        };
        let component = num(acc, "componentType").unwrap_or(0.) as u32;
        let normalized = acc.get("normalized") == Some(&Value::Bool(true));
        let size = match component {
            5120 | 5121 => 1,
            5122 | 5123 => 2,
            5125 | 5126 => 4,
            _ => return Err(err("unsupported component type")),
        };
        let view = acc
            .get("bufferView")
            .and_then(Value::as_u64)
            .ok_or_else(|| err("sparse accessors are not supported"))?;
        let (bytes, stride) = self.view(view as usize)?;
        let offset = num(acc, "byteOffset").unwrap_or(0.) as usize;
        let stride = if stride == 0 { size * comps } else { stride };
        let mut out = Vec::with_capacity(count * comps);
        for i in 0..count {
            for c in 0..comps {
                let at = offset + i * stride + c * size;
                let raw = bytes
                    .get(at..at + size)
                    .ok_or_else(|| err("accessor out of range"))?;
                let v = match component {
                    5126 => f32::from_le_bytes(raw.try_into().unwrap_or_default()),
                    5121 => {
                        let v = f32::from(raw[0]);
                        if normalized { v / 255. } else { v }
                    }
                    5123 => {
                        let v = f32::from(u16::from_le_bytes([raw[0], raw[1]]));
                        if normalized { v / 65535. } else { v }
                    }
                    5125 => u32::from_le_bytes(raw.try_into().unwrap_or_default()) as f32,
                    5120 => {
                        let v = f32::from(raw[0] as i8);
                        if normalized { (v / 127.).max(-1.) } else { v }
                    }
                    _ => {
                        let v = f32::from(i16::from_le_bytes([raw[0], raw[1]]));
                        if normalized { (v / 32767.).max(-1.) } else { v }
                    }
                };
                out.push(v);
            }
        }
        Ok((out, comps))
    }

    fn indices(&self, index: usize) -> Result<Vec<u32>, GlbError> {
        let acc = self
            .get("accessors", index)
            .ok_or_else(|| err("missing accessor"))?;
        let count = num(acc, "count").unwrap_or(0.) as usize;
        let component = num(acc, "componentType").unwrap_or(0.) as u32;
        let view = acc
            .get("bufferView")
            .and_then(Value::as_u64)
            .ok_or_else(|| err("index accessor has no bufferView"))?;
        let (bytes, _) = self.view(view as usize)?;
        let offset = num(acc, "byteOffset").unwrap_or(0.) as usize;
        let size = match component {
            5121 => 1,
            5123 => 2,
            5125 => 4,
            _ => return Err(err("unsupported index type")),
        };
        (0..count)
            .map(|i| {
                let at = offset + i * size;
                let raw = bytes
                    .get(at..at + size)
                    .ok_or_else(|| err("index out of range"))?;
                Ok(match size {
                    1 => u32::from(raw[0]),
                    2 => u32::from(u16::from_le_bytes([raw[0], raw[1]])),
                    _ => u32::from_le_bytes(raw.try_into().unwrap_or_default()),
                })
            })
            .collect()
    }
}

fn num(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64)
}

fn floats(v: Option<&Value>) -> Vec<f32> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_f64)
                .map(|f| f as f32)
                .collect()
        })
        .unwrap_or_default()
}

fn node_matrix(node: &Value) -> Mat4 {
    let m = floats(node.get("matrix"));
    if m.len() == 16 {
        let mut out = [0.; 16];
        out.copy_from_slice(&m);
        return Mat4(out);
    }
    let t = floats(node.get("translation"));
    let r = floats(node.get("rotation"));
    let s = floats(node.get("scale"));
    Mat4::from_trs(
        if t.len() == 3 {
            vec3(t[0], t[1], t[2])
        } else {
            Vec3::ZERO
        },
        if r.len() == 4 {
            Quat {
                x: r[0],
                y: r[1],
                z: r[2],
                w: r[3],
            }
        } else {
            Quat::IDENTITY
        },
        if s.len() == 3 {
            vec3(s[0], s[1], s[2])
        } else {
            vec3(1., 1., 1.)
        },
    )
}

/// Parses a model; `screen` marks the meshes of the node named [`SCREEN_NODE`] (their material
/// becomes the live screen, as `createImportedPhoneScene` swaps it).
pub fn load(data: &[u8]) -> Result<Model, GlbError> {
    let doc = Doc::parse(data)?;
    let mut model = Model::default();

    let textures = doc
        .json
        .get("textures")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut texture_slots = Vec::with_capacity(textures.len());
    for texture in &textures {
        let source = texture
            .get("extensions")
            .and_then(|e| e.get("EXT_texture_webp"))
            .and_then(|e| e.get("source"))
            .or_else(|| texture.get("source"))
            .and_then(Value::as_u64);
        let repeat = texture
            .get("sampler")
            .and_then(Value::as_u64)
            .and_then(|s| doc.get("samplers", s as usize))
            .and_then(|s| num(s, "wrapS"))
            .is_none_or(|w| w as u32 == 10497);
        let decoded = source
            .and_then(|s| doc.get("images", s as usize))
            .and_then(|image| image.get("bufferView").and_then(Value::as_u64))
            .and_then(|view| doc.view(view as usize).ok())
            .and_then(|(bytes, _)| image::load_from_memory(bytes).ok())
            .map(|image| image.to_rgba8());
        texture_slots.push(decoded.map(|rgba| {
            let (w, h) = rgba.dimensions();
            model.textures.push(Texture::new(
                w,
                h,
                rgba.pixels().map(|p| p.0).collect(),
                repeat,
            ));
            model.textures.len() - 1
        }));
    }
    let tex = |info: Option<&Value>| -> Option<TexRef> {
        let info = info?;
        let index = info.get("index")?.as_u64()? as usize;
        Some(TexRef {
            texture: (*texture_slots.get(index)?)?,
            uv1: info.get("texCoord").and_then(Value::as_u64) == Some(1),
        })
    };

    for material in doc
        .json
        .get("materials")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let pbr = material.get("pbrMetallicRoughness");
        let color = floats(pbr.and_then(|p| p.get("baseColorFactor")));
        let clearcoat = material
            .get("extensions")
            .and_then(|e| e.get("KHR_materials_clearcoat"));
        model.materials.push(Material {
            color: if color.len() == 4 {
                [color[0], color[1], color[2], color[3]]
            } else {
                [1., 1., 1., 1.]
            },
            color_map: tex(pbr.and_then(|p| p.get("baseColorTexture"))),
            metalness: pbr.and_then(|p| num(p, "metallicFactor")).unwrap_or(1.) as f32,
            roughness: pbr.and_then(|p| num(p, "roughnessFactor")).unwrap_or(1.) as f32,
            metal_rough_map: tex(pbr.and_then(|p| p.get("metallicRoughnessTexture"))),
            clearcoat: clearcoat
                .and_then(|c| num(c, "clearcoatFactor"))
                .unwrap_or(0.) as f32,
            clearcoat_roughness: clearcoat
                .and_then(|c| num(c, "clearcoatRoughnessFactor"))
                .unwrap_or(0.) as f32,
            blend: material.get("alphaMode").and_then(Value::as_str) == Some("BLEND"),
            double_sided: material.get("doubleSided") == Some(&Value::Bool(true)),
            shading: Shading::Lit,
        });
    }
    let default_material = model.materials.len();
    model.materials.push(Material::standard(0xffffff, 0., 1.));
    let mut screen_material = None;

    let scene = doc.json.get("scene").and_then(Value::as_u64).unwrap_or(0) as usize;
    let roots: Vec<usize> = doc
        .get("scenes", scene)
        .and_then(|s| s.get("nodes"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_u64)
                .map(|n| n as usize)
                .collect()
        })
        .unwrap_or_default();
    // Depth first in document order: three sorts transparent meshes at one depth by creation.
    let mut stack: Vec<(usize, Mat4)> = roots
        .into_iter()
        .rev()
        .map(|n| (n, Mat4::IDENTITY))
        .collect();
    while let Some((index, parent)) = stack.pop() {
        let Some(node) = doc.get("nodes", index) else {
            continue;
        };
        let world = parent.mul(&node_matrix(node));
        for child in node
            .get("children")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .rev()
        {
            if let Some(c) = child.as_u64() {
                stack.push((c as usize, world));
            }
        }
        let Some(mesh) = node
            .get("mesh")
            .and_then(Value::as_u64)
            .and_then(|m| doc.get("meshes", m as usize))
        else {
            continue;
        };
        let is_screen = node.get("name").and_then(Value::as_str) == Some(SCREEN_NODE);
        for primitive in mesh
            .get("primitives")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if num(primitive, "mode").is_some_and(|m| m as u32 != 4) {
                continue;
            }
            let attrs = primitive.get("attributes");
            let attr = |name: &str| attrs.and_then(|a| a.get(name)).and_then(Value::as_u64);
            let Some(position) = attr("POSITION") else {
                continue;
            };
            let (pos, _) = doc.floats(position as usize)?;
            let positions: Vec<Vec3> = pos
                .as_chunks::<3>()
                .0
                .iter()
                .map(|p| world.point(vec3(p[0], p[1], p[2])))
                .collect();
            let normals = match attr("NORMAL") {
                Some(n) => doc
                    .floats(n as usize)?
                    .0
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|n| world.normal(vec3(n[0], n[1], n[2])))
                    .collect(),
                None => Vec::new(),
            };
            let uv = |name: &str| -> Result<Vec<[f32; 2]>, GlbError> {
                Ok(match attr(name) {
                    Some(a) => doc
                        .floats(a as usize)?
                        .0
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|t| [t[0], t[1]])
                        .collect(),
                    None => Vec::new(),
                })
            };
            let colors = match attr("COLOR_0") {
                Some(c) => {
                    let (values, comps) = doc.floats(c as usize)?;
                    values
                        .chunks_exact(comps)
                        .map(|c| [c[0], c[1], c[2], if comps == 4 { c[3] } else { 1. }])
                        .collect()
                }
                None => Vec::new(),
            };
            let indices = match primitive.get("indices").and_then(Value::as_u64) {
                Some(i) => doc.indices(i as usize)?,
                None => (0..positions.len() as u32).collect(),
            };
            let material = if is_screen {
                *screen_material.get_or_insert_with(|| {
                    model.materials.push(Material::screen(false));
                    model.materials.len() - 1
                })
            } else {
                primitive
                    .get("material")
                    .and_then(Value::as_u64)
                    .map_or(default_material, |m| m as usize)
            };
            let uv0 = uv("TEXCOORD_0")?;
            let uv1 = uv("TEXCOORD_1")?;
            model.meshes.push(
                Mesh {
                    positions,
                    normals,
                    uv0,
                    uv1,
                    colors,
                    indices,
                    material,
                    ..Mesh::default()
                }
                .finish(),
            );
        }
    }
    Ok(model)
}
