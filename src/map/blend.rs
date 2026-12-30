//! WGPU-backed raster overlay blending for the map.
//!
//! egui's regular image painter uses source-over alpha blending.  Multiply
//! needs a different fixed-function blend state, so raster overlays use a
//! small paint callback when that mode is selected.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use eframe::{
    egui,
    egui_wgpu::{self, wgpu, wgpu::util::DeviceExt},
};
use walkers::TileId;

const MULTIPLY_SHADER: &str = r#"
struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

struct UvTransform {
    offset: vec2<f32>,
    scale: vec2<f32>,
    // Scales the tile's alpha, so a tile can fade in or out of the multiply.
    opacity: f32,
};

@group(0) @binding(0) var overlay_texture: texture_2d<f32>;
@group(0) @binding(1) var overlay_sampler: sampler;
@group(0) @binding(2) var<uniform> uv_transform: UvTransform;

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOut {
    // One oversized triangle covers the whole viewport (egui sets it to the callback rect),
    // so no vertex buffer is needed. uv runs 0..1 across the visible part of the rect.
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0,  1.0),
        vec2<f32>(-1.0, -3.0),
        vec2<f32>( 3.0,  1.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 2.0),
        vec2<f32>(2.0, 0.0),
    );

    var out: VertexOut;
    out.position = vec4<f32>(positions[vertex_index], 0.0, 1.0);
    out.uv = uv_transform.offset + uvs[vertex_index] * uv_transform.scale;
    return out;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let color = textureSample(overlay_texture, overlay_sampler, in.uv);
    let alpha = color.a * uv_transform.opacity;
    // The blend state computes:
    //   destination * (1 - alpha) + destination * color * alpha
    return vec4<f32>(color.rgb * alpha, alpha);
}
"#;

const MULTIPLY_VECTOR_SHADER: &str = r#"
struct VertexIn {
    @location(0) position: vec2<f32>,
    @location(1) color: vec4<f32>,
};

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) color: vec4<f32>,
};

@vertex
fn vs_main(in: VertexIn) -> VertexOut {
    var out: VertexOut;
    out.position = vec4<f32>(in.position, 0.0, 1.0);
    out.color = in.color;
    return out;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    return vec4<f32>(in.color.rgb * in.color.a, in.color.a);
}
"#;

/// Vertex layout uploaded to the GPU: position in clip space (-1..1, y up), colour as
/// straight (unpremultiplied) sRGB-encoded RGBA bytes. Must match the pipeline's attributes.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct MultiplyVertex {
    position: [f32; 2],
    color: [u8; 4],
}

/// Uniform contents for one tile draw: `[u_offset, v_offset, u_scale, v_scale, opacity, pad..]`,
/// padded to 32 bytes to cover the WGSL struct.
type SlotParams = [f32; 8];

struct CachedUvSlot {
    uv_buffer: wgpu::Buffer,
    uv_transform: SlotParams,
    bind_group: wgpu::BindGroup,
}

struct GpuOverlayTexture {
    revision: usize,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    slots: HashMap<[u32; 4], CachedUvSlot>,
    /// Last frame that drew this texture; see [`sweep_idle`].
    last_used: Instant,
}

/// A GPU tile texture nobody has drawn for this long is released. Drawing it again just
/// uploads it from the CPU pixels the callback carries, so this only trades a little
/// re-upload work for not holding every tile ever panned over.
const TEXTURE_IDLE: Duration = Duration::from_secs(20);

/// How often idle textures are looked for. The sweep walks every cached texture, so it runs
/// well below the frame rate.
const SWEEP_EVERY: Duration = Duration::from_secs(2);

/// Drops the entries of `map` last used more than `idle` before `now`; returns how many.
fn sweep_idle<T>(
    map: &mut HashMap<u64, T>,
    now: Instant,
    idle: Duration,
    last_used: impl Fn(&T) -> Instant,
) -> usize {
    let before = map.len();
    map.retain(|_, entry| now.saturating_duration_since(last_used(entry)) <= idle);
    before - map.len()
}

/// GPU buffers for one vector layer. The `Weak` handles identify which CPU payload the
/// buffers were uploaded from, without keeping that payload alive.
struct GpuVectorMesh {
    vertices: Weak<Vec<MultiplyVertex>>,
    indices: Weak<Vec<u32>>,
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,
    index_count: u32,
}

/// Pipelines and per-layer GPU state, stored in eframe's `callback_resources`. Only the
/// render thread touches it, from `prepare` and `paint`. Textures are released after
/// [`TEXTURE_IDLE`] unused; vector meshes are dropped once their CPU payload is gone.
struct MultiplyResources {
    pipeline: wgpu::RenderPipeline,
    vector_pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    textures: HashMap<u64, GpuOverlayTexture>,
    vectors: HashMap<u64, GpuVectorMesh>,
    last_sweep: Instant,
}

impl MultiplyResources {
    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("map multiply overlay shader"),
            source: wgpu::ShaderSource::Wgsl(MULTIPLY_SHADER.into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("map multiply overlay bind group layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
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
            label: Some("map multiply overlay pipeline layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("map multiply overlay pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    // Multiply: dst * (src.rgb * a) + dst * (1 - a), with the shader having
                    // premultiplied src by alpha. Alpha keeps the destination's coverage and
                    // adds the source's where the destination is not already opaque.
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::Dst,
                            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::OneMinusDstAlpha,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            multiview_mask: None,
            cache: None,
        });
        let vector_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("map multiply vector overlay shader"),
            source: wgpu::ShaderSource::Wgsl(MULTIPLY_VECTOR_SHADER.into()),
        });
        let vector_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("map multiply vector overlay pipeline layout"),
                bind_group_layouts: &[],
                immediate_size: 0,
            });
        let vector_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("map multiply vector overlay pipeline"),
            layout: Some(&vector_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &vector_shader,
                entry_point: Some("vs_main"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<MultiplyVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x2,
                            offset: 0,
                            shader_location: 0,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Unorm8x4,
                            offset: 8,
                            shader_location: 1,
                        },
                    ],
                })],
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &vector_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::Dst,
                            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::OneMinusDstAlpha,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("map multiply overlay sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Self {
            pipeline,
            vector_pipeline,
            bind_group_layout,
            sampler,
            textures: HashMap::new(),
            vectors: HashMap::new(),
            last_sweep: Instant::now(),
        }
    }

    /// Releases tile textures idle for [`TEXTURE_IDLE`], at most every [`SWEEP_EVERY`].
    /// Called at the start of `prepare`; anything drawn this frame is stamped after the
    /// sweep and a texture drawn again after being swept is simply re-uploaded.
    fn sweep(&mut self, now: Instant) {
        if now.saturating_duration_since(self.last_sweep) < SWEEP_EVERY {
            return;
        }
        self.last_sweep = now;
        sweep_idle(&mut self.textures, now, TEXTURE_IDLE, |t| t.last_used);
    }
}

/// Register the resources once against eframe's renderer.
pub fn install(render_state: &egui_wgpu::RenderState) {
    let resources = MultiplyResources::new(&render_state.device, render_state.target_format);
    render_state
        .renderer
        .write()
        .callback_resources
        .insert(resources);
}

/// Convert egui's internally premultiplied colors back to ordinary RGBA for
/// sampling in the multiply shader.
pub fn unmultiplied_rgba(image: &egui::ColorImage) -> Arc<[u8]> {
    let mut bytes = Vec::with_capacity(image.pixels.len() * 4);
    for pixel in &image.pixels {
        bytes.extend_from_slice(&pixel.to_srgba_unmultiplied());
    }
    bytes.into()
}

/// Packs layer (4 bits used, bits 60+), zoom (6 bits, 54..60) and tile x/y (27 bits each)
/// into one cache key, so tiles of different layers and zooms never collide.
fn texture_key(layer: u8, tile_id: TileId) -> u64 {
    ((layer as u64) << 60)
        | ((tile_id.zoom as u64) << 54)
        | ((tile_id.x as u64) << 27)
        | tile_id.y as u64
}

fn full_tile_uv() -> egui::Rect {
    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0))
}

fn uv_slot_key(uv: egui::Rect) -> [u32; 4] {
    [
        uv.min.x.to_bits(),
        uv.min.y.to_bits(),
        uv.max.x.to_bits(),
        uv.max.y.to_bits(),
    ]
}

fn compose_uv_transform(uv: egui::Rect, clip: [f32; 4]) -> [f32; 4] {
    [
        uv.min.x + clip[0] * uv.width(),
        uv.min.y + clip[1] * uv.height(),
        clip[2] * uv.width(),
        clip[3] * uv.height(),
    ]
}

/// Paint callback multiplying one 256x256 map tile (`pixels`, straight RGBA) into `rect`.
/// The GPU texture is cached by layer and tile and re-uploaded only when `revision` changes.
pub fn callback(
    layer: u8,
    tile_id: TileId,
    revision: usize,
    pixels: Arc<[u8]>,
    rect: egui::Rect,
) -> egui::PaintCallback {
    callback_with_uv(layer, tile_id, revision, pixels, rect, full_tile_uv(), 1.0)
}

/// Paint callback multiplying a UV sub-rectangle of one 256x256 map tile into `rect`.
/// `opacity` (0..=1) scales the tile's own alpha, which is how tiles fade in or out.
pub fn callback_with_uv(
    layer: u8,
    tile_id: TileId,
    revision: usize,
    pixels: Arc<[u8]>,
    rect: egui::Rect,
    uv: egui::Rect,
    opacity: f32,
) -> egui::PaintCallback {
    image_callback_with_uv(
        texture_key(layer, tile_id),
        revision,
        pixels,
        [256, 256],
        rect,
        uv,
        opacity,
    )
}

/// As [`callback`] for an arbitrary-size RGBA image under a caller-chosen cache `key`.
/// A `pixels` length that does not equal `size` x 4 is silently not drawn.
pub fn image_callback(
    key: u64,
    revision: usize,
    pixels: Arc<[u8]>,
    size: [u32; 2],
    rect: egui::Rect,
) -> egui::PaintCallback {
    image_callback_with_uv(key, revision, pixels, size, rect, full_tile_uv(), 1.0)
}

fn image_callback_with_uv(
    key: u64,
    revision: usize,
    pixels: Arc<[u8]>,
    size: [u32; 2],
    rect: egui::Rect,
    uv: egui::Rect,
    opacity: f32,
) -> egui::PaintCallback {
    egui_wgpu::Callback::new_paint_callback(
        rect,
        MultiplyCallback {
            key,
            revision,
            pixels,
            size,
            rect,
            uv,
            opacity: opacity.clamp(0.0, 1.0),
        },
    )
}

struct MultiplyCallback {
    key: u64,
    revision: usize,
    pixels: Arc<[u8]>,
    size: [u32; 2],
    rect: egui::Rect,
    uv: egui::Rect,
    opacity: f32,
}

/// `[u_offset, v_offset, u_scale, v_scale]` selecting the on-screen part of the image.
///
/// The rect is snapped to whole device pixels the way egui snaps its viewport, then
/// intersected with the screen. When the rect hangs off an edge, the viewport covers only the
/// visible part, so the UVs must cover the matching slice of the texture or it would be squashed.
fn clipped_uv_transform(
    rect: egui::Rect,
    pixels_per_point: f32,
    screen_size_px: [u32; 2],
) -> [f32; 4] {
    let left = (pixels_per_point * rect.min.x).round() as i32;
    let top = (pixels_per_point * rect.min.y).round() as i32;
    let right = (pixels_per_point * rect.max.x).round() as i32;
    let bottom = (pixels_per_point * rect.max.y).round() as i32;
    let width = (right - left).max(1) as f32;
    let height = (bottom - top).max(1) as f32;
    let screen_width = screen_size_px[0] as i32;
    let screen_height = screen_size_px[1] as i32;
    let visible_left = left.clamp(0, screen_width);
    let visible_top = top.clamp(0, screen_height);
    let visible_right = right.clamp(visible_left, screen_width);
    let visible_bottom = bottom.clamp(visible_top, screen_height);

    [
        (visible_left - left) as f32 / width,
        (visible_top - top) as f32 / height,
        (visible_right - visible_left) as f32 / width,
        (visible_bottom - visible_top) as f32 / height,
    ]
}

impl egui_wgpu::CallbackTrait for MultiplyCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        screen_descriptor: &egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(resources) = callback_resources.get_mut::<MultiplyResources>() else {
            return Vec::new();
        };
        let now = Instant::now();
        resources.sweep(now);
        let clip = clipped_uv_transform(
            self.rect,
            screen_descriptor.pixels_per_point,
            screen_descriptor.size_in_pixels,
        );
        let [u0, v0, du, dv] = compose_uv_transform(self.uv, clip);
        let uv_transform: SlotParams = [u0, v0, du, dv, self.opacity, 0.0, 0.0, 0.0];
        let slot_key = uv_slot_key(self.uv);
        let needs_upload = resources
            .textures
            .get(&self.key)
            .is_none_or(|texture| texture.revision != self.revision);

        if needs_upload {
            if self.size[0] == 0
                || self.size[1] == 0
                || self.pixels.len() != self.size[0] as usize * self.size[1] as usize * 4
            {
                return Vec::new();
            }
            let size = wgpu::Extent3d {
                width: self.size[0],
                height: self.size[1],
                depth_or_array_layers: 1,
            };
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("map multiply overlay texture"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                // egui's framebuffer and texture path operate on gamma-encoded
                // color values, so keep these samples unconverted as well.
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &self.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * size.width),
                    rows_per_image: Some(size.height),
                },
                size,
            );
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            resources.textures.insert(
                self.key,
                GpuOverlayTexture {
                    revision: self.revision,
                    _texture: texture,
                    view,
                    slots: HashMap::new(),
                    last_used: now,
                },
            );
        }

        let Some(texture) = resources.textures.get_mut(&self.key) else {
            return Vec::new();
        };
        texture.last_used = now;
        if let Some(slot) = texture.slots.get_mut(&slot_key) {
            if slot.uv_transform != uv_transform {
                queue.write_buffer(&slot.uv_buffer, 0, bytemuck::cast_slice(&uv_transform));
                slot.uv_transform = uv_transform;
            }
        } else {
            let uv_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("map multiply overlay UV transform"),
                contents: bytemuck::cast_slice(&uv_transform),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("map multiply overlay bind group"),
                layout: &resources.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&texture.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&resources.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: uv_buffer.as_entire_binding(),
                    },
                ],
            });
            texture.slots.insert(
                slot_key,
                CachedUvSlot {
                    uv_buffer,
                    uv_transform,
                    bind_group,
                },
            );
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(resources) = callback_resources.get::<MultiplyResources>() else {
            return;
        };
        let Some(texture) = resources.textures.get(&self.key) else {
            return;
        };
        let Some(slot) = texture.slots.get(&uv_slot_key(self.uv)) else {
            return;
        };
        render_pass.set_pipeline(&resources.pipeline);
        render_pass.set_bind_group(0, &slot.bind_group, &[]);
        render_pass.draw(0..3, 0..1);
    }
}

/// One-shot variant of the vector multiply callback. It builds a fresh cache each call, so
/// it never reuses packed buffers; per-frame callers keep a `VectorCallbackCache` instead.
/// `None` when the rect or the meshes are empty.
pub fn vector_callback(
    key: u64,
    revision: usize,
    meshes: &[&egui::Mesh],
    rect: egui::Rect,
) -> Option<egui::PaintCallback> {
    VectorCallbackCache::default().get_or_create(
        key,
        VectorRevisions {
            vertices: revision,
            topology: revision,
        },
        rect,
        meshes.iter().copied(),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct VectorRevisions {
    pub vertices: usize,
    /// Changes when indices, mesh order, or per-mesh vertex counts change.
    pub topology: usize,
}

#[derive(PartialEq, Eq)]
struct VectorViewKey {
    layer: u64,
    revisions: VectorRevisions,
    rect: [u32; 4],
}

struct PackedVectorMesh {
    // Vec ownership avoids copying into an Arc slice. GPU weak identities
    // retain only this metadata after the last callback releases the buffers.
    vertices: Arc<Vec<MultiplyVertex>>,
    indices: Arc<Vec<u32>>,
}

struct CachedVectorCallback {
    key: VectorViewKey,
    packed: Arc<PackedVectorMesh>,
    paint: egui::PaintCallback,
}

/// One callback and its packed payload, owned by the source mesh cache.
#[derive(Default)]
pub(crate) struct VectorCallbackCache {
    cached: Option<CachedVectorCallback>,
}

impl VectorCallbackCache {
    /// Returns the cached callback if layer, revisions and rect are unchanged; otherwise
    /// repacks only what changed. Vertices are rebuilt when the vertex revision or rect
    /// changes (they are stored in rect-relative clip space), indices only when topology
    /// changes. `None` for an empty rect or empty meshes (and the cache is cleared).
    pub fn get_or_create<'a>(
        &mut self,
        layer: u64,
        revisions: VectorRevisions,
        rect: egui::Rect,
        meshes: impl Iterator<Item = &'a egui::Mesh> + Clone,
    ) -> Option<egui::PaintCallback> {
        let key = VectorViewKey {
            layer,
            revisions,
            rect: [
                rect.min.x.to_bits(),
                rect.min.y.to_bits(),
                rect.max.x.to_bits(),
                rect.max.y.to_bits(),
            ],
        };
        if let Some(cached) = &self.cached
            && cached.key == key
        {
            return Some(cached.paint.clone());
        }
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            self.cached = None;
            return None;
        }
        let (vertex_count, index_count) =
            meshes.clone().fold((0, 0), |(vertices, indices), mesh| {
                (vertices + mesh.vertices.len(), indices + mesh.indices.len())
            });
        if vertex_count == 0 || index_count == 0 {
            self.cached = None;
            return None;
        }

        let vertices = if let Some(cached) = &self.cached
            && cached.key.revisions.vertices == revisions.vertices
            && cached.key.rect == key.rect
        {
            cached.packed.vertices.clone()
        } else {
            let mut vertices = Vec::with_capacity(vertex_count);
            for mesh in meshes.clone() {
                vertices.extend(mesh.vertices.iter().map(|vertex| {
                    let x = ((vertex.pos.x - rect.min.x) / rect.width()) * 2.0 - 1.0;
                    // egui points (y down) to clip space (y up) within the callback rect.
                    let y = 1.0 - ((vertex.pos.y - rect.min.y) / rect.height()) * 2.0;
                    MultiplyVertex {
                        position: [x, y],
                        color: vertex.color.to_srgba_unmultiplied(),
                    }
                }));
            }
            Arc::new(vertices)
        };
        let indices = if let Some(cached) = &self.cached
            && cached.key.revisions.topology == revisions.topology
        {
            cached.packed.indices.clone()
        } else {
            let mut indices = Vec::with_capacity(index_count);
            let mut vertex_count = 0;
            for mesh in meshes {
                // Each mesh's indices are local to its own vertices; offset into the merged list.
                let vertex_base = vertex_count as u32;
                indices.extend(mesh.indices.iter().map(|index| vertex_base + index));
                vertex_count += mesh.vertices.len();
            }
            Arc::new(indices)
        };
        let packed = Arc::new(PackedVectorMesh { vertices, indices });
        let paint = egui_wgpu::Callback::new_paint_callback(
            rect,
            MultiplyVectorCallback {
                key: layer,
                packed: packed.clone(),
            },
        );
        self.cached = Some(CachedVectorCallback {
            key,
            packed,
            paint: paint.clone(),
        });
        Some(paint)
    }
}

struct MultiplyVectorCallback {
    key: u64,
    packed: Arc<PackedVectorMesh>,
}

impl MultiplyVectorCallback {
    fn prepare_buffers(&self, device: &wgpu::Device, resources: &mut MultiplyResources) {
        // A weak topology reference does not retain CPU payloads. Keep a
        // resident index buffer across view changes while that topology is
        // owned by a live source/callback, and retire abandoned layers here.
        resources
            .vectors
            .retain(|_, mesh| mesh.indices.strong_count() > 0);
        let vertices = &self.packed.vertices;
        let indices = &self.packed.indices;
        if let Some(mesh) = resources.vectors.get_mut(&self.key) {
            if !std::ptr::eq(mesh.vertices.as_ptr(), Arc::as_ptr(vertices)) {
                mesh.vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("site finder multiply vertices"),
                    contents: bytemuck::cast_slice(vertices),
                    usage: wgpu::BufferUsages::VERTEX,
                });
                mesh.vertices = Arc::downgrade(vertices);
            }
            if !std::ptr::eq(mesh.indices.as_ptr(), Arc::as_ptr(indices)) {
                mesh.index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("site finder multiply indices"),
                    contents: bytemuck::cast_slice(indices),
                    usage: wgpu::BufferUsages::INDEX,
                });
                mesh.indices = Arc::downgrade(indices);
                mesh.index_count = indices.len() as u32;
            }
            return;
        }
        let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("site finder multiply vertices"),
            contents: bytemuck::cast_slice(vertices),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("site finder multiply indices"),
            contents: bytemuck::cast_slice(indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        resources.vectors.insert(
            self.key,
            GpuVectorMesh {
                vertices: Arc::downgrade(vertices),
                indices: Arc::downgrade(indices),
                vertex_buffer,
                index_buffer,
                index_count: indices.len() as u32,
            },
        );
    }
}

impl egui_wgpu::CallbackTrait for MultiplyVectorCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        _queue: &wgpu::Queue,
        _screen_descriptor: &egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(resources) = callback_resources.get_mut::<MultiplyResources>() else {
            return Vec::new();
        };
        self.prepare_buffers(device, resources);
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(resources) = callback_resources.get::<MultiplyResources>() else {
            return;
        };
        let Some(mesh) = resources.vectors.get(&self.key) else {
            return;
        };
        render_pass.set_pipeline(&resources.vector_pipeline);
        render_pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
        render_pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        render_pass.draw_indexed(0..mesh.index_count, 0, 0..1);
    }
}

#[cfg(test)]
#[path = "blend/vector_tests.rs"]
mod vector_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_releases_only_entries_idle_longer_than_the_limit() {
        let start = Instant::now();
        let mut map: HashMap<u64, Instant> = HashMap::new();
        map.insert(1, start);
        map.insert(2, start + Duration::from_secs(15));
        map.insert(3, start + Duration::from_secs(30));
        let now = start + Duration::from_secs(30);

        let released = sweep_idle(&mut map, now, Duration::from_secs(20), |t| *t);

        assert_eq!(released, 1);
        assert!(!map.contains_key(&1), "idle 30 s is released");
        assert!(map.contains_key(&2), "idle 15 s is kept");
        assert!(map.contains_key(&3), "just used is kept");
    }

    #[test]
    fn sweep_tolerates_entries_stamped_after_now() {
        let now = Instant::now();
        let mut map: HashMap<u64, Instant> = HashMap::new();
        map.insert(1, now + Duration::from_secs(5));
        assert_eq!(sweep_idle(&mut map, now, Duration::ZERO, |t| *t), 0);
    }

    #[test]
    fn clipped_raster_viewport_keeps_the_matching_uv_slice() {
        assert_eq!(
            clipped_uv_transform(
                egui::Rect::from_min_max(egui::pos2(-50.0, 0.0), egui::pos2(50.0, 100.0)),
                1.0,
                [100, 100],
            ),
            [0.5, 0.0, 0.5, 1.0]
        );
        assert_eq!(
            clipped_uv_transform(
                egui::Rect::from_min_max(egui::pos2(50.0, 0.0), egui::pos2(150.0, 100.0)),
                1.0,
                [100, 100],
            ),
            [0.0, 0.0, 0.5, 1.0]
        );
        assert_eq!(
            compose_uv_transform(
                egui::Rect::from_min_max(egui::pos2(0.5, 0.25), egui::pos2(0.75, 0.5)),
                [0.2, 0.0, 0.8, 1.0],
            ),
            [0.55, 0.25, 0.2, 0.25]
        );
    }

    #[test]
    fn multiply_pipeline_passes_wgpu_validation() {
        let _hardware = crate::engine::gpu::hardware_test_guard();
        let Some((device, _queue)) = pollster::block_on(async {
            let instance = wgpu::Instance::default();
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions::default())
                .await
                .ok()?;
            adapter
                .request_device(&wgpu::DeviceDescriptor::default())
                .await
                .ok()
        }) else {
            // A machine without a usable adapter cannot exercise this path.
            return;
        };

        let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let _resources = MultiplyResources::new(&device, wgpu::TextureFormat::Bgra8Unorm);
        let error = pollster::block_on(error_scope.pop());
        assert!(
            error.is_none(),
            "multiply pipeline validation failed: {error:?}"
        );
    }
}
