//! GPU video renderer: NV12 textures + a WGSL shader doing YUV → RGB, drawn through an
//! egui-wgpu paint callback. One `GpuTile` per video surface, keyed by id (one in 0.1.0; the view rect is kept for a later zoom/fill).

use std::collections::HashMap;
use std::sync::Arc;

use eframe::egui_wgpu::{self, wgpu};
use video::{ColorSpace, Frame};

const SHADER: &str = r#"
struct Uniforms {
    row_r: vec4<f32>,
    row_g: vec4<f32>,
    row_b: vec4<f32>,
    // x: 1.0 when the framebuffer is sRGB (output must be linear)
    flags: vec4<f32>,
    // Part of the picture shown (digital zoom): x, y, width, height in texture space.
    view: vec4<f32>,
};

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var uv_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> u: Uniforms;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// One oversized triangle covering the viewport (which egui sets to the tile rect).
@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VOut {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var o: VOut;
    o.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    o.uv = u.view.xy + vec2<f32>(x, y) * u.view.zw;
    return o;
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

@fragment
fn fs_main(in: VOut) -> @location(0) vec4<f32> {
    let yuv = vec3<f32>(textureSample(y_tex, samp, in.uv).r, textureSample(uv_tex, samp, in.uv).rg);
    var rgb = clamp(vec3<f32>(
        dot(u.row_r.xyz, yuv) + u.row_r.w,
        dot(u.row_g.xyz, yuv) + u.row_g.w,
        dot(u.row_b.xyz, yuv) + u.row_b.w,
    ), vec3<f32>(0.0), vec3<f32>(1.0));
    if (u.flags.x > 0.5) {
        rgb = srgb_to_linear(rgb);
    }
    return vec4<f32>(rgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniforms {
    rows: [[f32; 4]; 3],
    flags: [f32; 4],
    view: [f32; 4],
}

/// The whole picture (no zoom), as [x, y, width, height] in texture space.
pub const FULL_VIEW: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// Rows of the YUV → RGB transform (coefficients on Y, Cb, Cr plus a constant offset),
/// with the limited-range expansion folded in.
pub(crate) fn color_rows(color: ColorSpace, full_range: bool) -> [[f32; 4]; 3] {
    let (kr, kb) = match color {
        ColorSpace::Bt601 => (0.299f32, 0.114f32),
        ColorSpace::Bt709 => (0.2126, 0.0722),
    };
    let kg = 1.0 - kr - kb;
    let (ys, yo, cs) = if full_range {
        (1.0, 0.0, 1.0)
    } else {
        (255.0 / 219.0, 16.0 / 255.0, 255.0 / 224.0)
    };
    // Coefficients on (Y, Cb, Cr) with Cb/Cr centred on zero.
    let rows = [
        [1.0, 0.0, 2.0 * (1.0 - kr)],
        [
            1.0,
            -2.0 * kb * (1.0 - kb) / kg,
            -2.0 * kr * (1.0 - kr) / kg,
        ],
        [1.0, 2.0 * (1.0 - kb), 0.0],
    ];
    rows.map(|[ay, acb, acr]| {
        let offset = -(ay * ys * yo) - 0.5 * cs * (acb + acr);
        [ay * ys, acb * cs, acr * cs, offset]
    })
}

struct GpuTile {
    size: (u32, u32),
    y: wgpu::Texture,
    uv: wgpu::Texture,
    uniforms: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    /// Uniforms last written (the view changes without a new frame).
    u: Uniforms,
}

/// Shared GPU state, stored in egui-wgpu's callback resources.
pub struct VideoRenderer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    srgb_target: bool,
    tiles: HashMap<u64, GpuTile>,
}

impl VideoRenderer {
    pub fn install(rs: &egui_wgpu::RenderState) {
        let device = &rs.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tvtunerlink_yuv"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                multisampled: false,
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tvtunerlink_yuv_layout"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("tvtunerlink_yuv_pipeline_layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("tvtunerlink_yuv_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: rs.target_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("tvtunerlink_yuv_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        rs.renderer
            .write()
            .callback_resources
            .insert(VideoRenderer {
                pipeline,
                layout,
                sampler,
                srgb_target: rs.target_format.is_srgb(),
                tiles: HashMap::new(),
            });
    }

    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, id: u64, f: &Frame) {
        let size = (f.width, f.height);
        if self.tiles.get(&id).is_none_or(|t| t.size != size) {
            let tex = |label, w, h, format| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            };
            let y = tex(
                "tvtunerlink_y",
                f.width,
                f.height,
                wgpu::TextureFormat::R8Unorm,
            );
            let uv = tex(
                "tvtunerlink_uv",
                f.chroma_width(),
                f.chroma_height(),
                wgpu::TextureFormat::Rg8Unorm,
            );
            let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("tvtunerlink_yuv_uniforms"),
                size: std::mem::size_of::<Uniforms>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("tvtunerlink_yuv_bind_group"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(
                            &y.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(
                            &uv.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: uniforms.as_entire_binding(),
                    },
                ],
            });
            self.tiles.insert(
                id,
                GpuTile {
                    size,
                    y,
                    uv,
                    uniforms,
                    bind_group,
                    u: Uniforms {
                        rows: [[0.0; 4]; 3],
                        flags: [0.0; 4],
                        view: FULL_VIEW,
                    },
                },
            );
        }
        let srgb = self.srgb_target;
        let t = self.tiles.get_mut(&id).expect("just created");
        let write = |texture: &wgpu::Texture, data: &[u8], bytes_per_row: u32, w: u32, h: u32| {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        };
        write(&t.y, &f.y, f.width, f.width, f.height);
        write(
            &t.uv,
            &f.uv,
            f.chroma_width() * 2,
            f.chroma_width(),
            f.chroma_height(),
        );
        t.u.rows = color_rows(f.color, f.full_range);
        t.u.flags = [if srgb { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0];
        queue.write_buffer(&t.uniforms, 0, bytemuck::bytes_of(&t.u));
    }

    /// Show `view` of the tile's picture (digital zoom), if it changed.
    fn set_view(&mut self, queue: &wgpu::Queue, id: u64, view: [f32; 4]) {
        if let Some(t) = self.tiles.get_mut(&id)
            && t.u.view != view
        {
            t.u.view = view;
            queue.write_buffer(&t.uniforms, 0, bytemuck::bytes_of(&t.u));
        }
    }
}

/// Paint callback for one tile. `new_frame` is uploaded in `prepare`; without it the
/// last uploaded frame is drawn again.
pub struct VideoCallback {
    pub tile: u64,
    pub new_frame: Option<Arc<Frame>>,
    /// Part of the picture to show ([`FULL_VIEW`] unless zoomed).
    pub view: [f32; 4],
}

impl egui_wgpu::CallbackTrait for VideoCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen: &egui_wgpu::ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        if let Some(r) = resources.get_mut::<VideoRenderer>() {
            if let Some(f) = &self.new_frame {
                r.upload(device, queue, self.tile, f);
            }
            r.set_view(queue, self.tile, self.view);
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: eframe::egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(r) = resources.get::<VideoRenderer>() else {
            return;
        };
        let Some(t) = r.tiles.get(&self.tile) else {
            return;
        };
        pass.set_pipeline(&r.pipeline);
        pass.set_bind_group(0, &t.bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(rows: [[f32; 4]; 3], y: f32, cb: f32, cr: f32) -> [f32; 3] {
        rows.map(|r| r[0] * y + r[1] * cb + r[2] * cr + r[3])
    }

    #[test]
    fn limited_range_black_and_white() {
        for cs in [ColorSpace::Bt601, ColorSpace::Bt709] {
            let rows = color_rows(cs, false);
            let black = apply(rows, 16.0 / 255.0, 0.5 + 0.5 / 255.0 - 0.5 / 255.0, 0.5);
            let white = apply(rows, 235.0 / 255.0, 0.5, 0.5);
            for c in black {
                assert!(c.abs() < 0.01, "{cs:?} black {black:?}");
            }
            for c in white {
                assert!((c - 1.0).abs() < 0.01, "{cs:?} white {white:?}");
            }
        }
    }

    #[test]
    fn full_range_bt601_red() {
        // Pure red in full-range BT.601: Y=0.299, Cb=0.5-0.1687, Cr=1.0
        let rgb = apply(
            color_rows(ColorSpace::Bt601, true),
            0.299,
            0.5 - 0.168736,
            1.0,
        );
        assert!(
            (rgb[0] - 1.0).abs() < 0.01 && rgb[1].abs() < 0.01 && rgb[2].abs() < 0.01,
            "{rgb:?}"
        );
    }
}
