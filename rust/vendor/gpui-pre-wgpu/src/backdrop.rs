//! `backdrop-filter: blur()` over a whole window: what is painted before a mark in the scene
//! (`Window::paint_backdrop_blur`) is drawn into a texture, which is then blurred into the frame.

use gpui::{DevicePixels, Shadow, Size};

const SHADER: &str = r#"
struct Blur {
    // The step from one texel to the next along the blur, in pixels.
    step: vec2<i32>,
    deviation: f32,
    pad: u32,
}

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var<uniform> blur: Blur;

@vertex
fn vs_blur(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fs_blur(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let last = vec2<i32>(textureDimensions(source)) - 1;
    let here = vec2<i32>(position.xy);
    let reach = i32(ceil(blur.deviation * 3.0));
    var color = textureLoad(source, here, 0);
    var total = 1.0;
    for (var distance = 1; distance <= reach; distance++) {
        let part = f32(distance) / blur.deviation;
        let weight = exp(-0.5 * part * part);
        let offset = blur.step * distance;
        // Past the edge the picture goes on as it ends.
        color += weight * textureLoad(source, clamp(here + offset, vec2<i32>(0), last), 0);
        color += weight * textureLoad(source, clamp(here - offset, vec2<i32>(0), last), 0);
        total += 2.0 * weight;
    }
    return color / total;
}
"#;

/// The blur a shadow stands for; it is painted as one because the scene has no primitive for it
/// and every renderer matches on all of them.
pub(crate) fn blur_of(shadow: &Shadow) -> Option<f32> {
    let radius = shadow.blur_radius.as_f32();
    (radius < 0.).then_some(-radius)
}

struct Layer {
    view: wgpu::TextureView,
    across: wgpu::BindGroup,
    down: wgpu::BindGroup,
}

pub(crate) struct Backdrop {
    format: wgpu::TextureFormat,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    across: wgpu::Buffer,
    down: wgpu::Buffer,
    size: Size<DevicePixels>,
    /// What is behind, and the same blurred in one direction.
    layers: Option<[Layer; 2]>,
}

impl Backdrop {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("backdrop_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("backdrop_shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("backdrop_pipeline_layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("backdrop"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_blur"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_blur"),
                targets: &[Some(format.into())],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let uniform = || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("backdrop_blur"),
                size: 16,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        Self {
            format,
            pipeline,
            layout,
            across: uniform(),
            down: uniform(),
            size: Size::default(),
            layers: None,
        }
    }

    pub fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// Makes the textures ready for a frame. Every blur of it is of `deviation`.
    pub fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        size: Size<DevicePixels>,
        deviation: f32,
    ) {
        for (buffer, step) in [(&self.across, [1_i32, 0]), (&self.down, [0, 1])] {
            let mut bytes = [0; 16];
            bytes[..8].copy_from_slice(bytemuck::bytes_of(&step));
            bytes[8..12].copy_from_slice(bytemuck::bytes_of(&deviation));
            queue.write_buffer(buffer, 0, &bytes);
        }
        if self.layers.is_some() && self.size == size {
            return;
        }
        let layer = || {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("backdrop"),
                size: wgpu::Extent3d {
                    width: size.width.0 as u32,
                    height: size.height.0 as u32,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind = |uniform: &wgpu::Buffer| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("backdrop"),
                    layout: &self.layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: uniform.as_entire_binding(),
                        },
                    ],
                })
            };
            Layer {
                across: bind(&self.across),
                down: bind(&self.down),
                view,
            }
        };
        self.layers = Some([layer(), layer()]);
        self.size = size;
    }

    /// Where what is behind the next blur is drawn.
    pub fn target(&self) -> Option<&wgpu::TextureView> {
        self.layers.as_ref().map(|[behind, _]| &behind.view)
    }

    /// Blurs what is behind into `frame`, or in place for another blur over it.
    pub fn blur(&self, encoder: &mut wgpu::CommandEncoder, frame: Option<&wgpu::TextureView>) {
        let Some([behind, half]) = &self.layers else {
            return;
        };
        self.pass(encoder, &behind.across, &half.view);
        self.pass(encoder, &half.down, frame.unwrap_or(&behind.view));
    }

    fn pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::BindGroup,
        target: &wgpu::TextureView,
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("backdrop"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            ..Default::default()
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, source, &[]);
        pass.draw(0..3, 0..1);
    }
}
