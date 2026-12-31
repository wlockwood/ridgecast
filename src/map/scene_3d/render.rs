//! Retained native wgpu meshes for the main map pane.

use std::{
    collections::HashSet,
    mem::size_of,
    num::NonZeroUsize,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::Duration,
};

use eframe::{
    egui,
    egui_wgpu::{self, wgpu, wgpu::util::DeviceExt},
};
use lru::LruCache;

use super::camera::SceneFrame;

const COLOR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
const PICK_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Uint;
const PICK_BUFFER_COUNT: usize = 3;
// At most 192 MiB for RGBA color, Depth32Float and the lazy R32Uint pick target.
pub(crate) const MAX_TARGET_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_DRAWS: usize = 1024;
const MAX_CACHED_ENTRIES: NonZeroUsize = NonZeroUsize::new(2 * MAX_DRAWS).unwrap();
const MIB: usize = 1024 * 1024;
const GEOMETRY_CACHE_BYTES: usize = 64 * MIB;
const TEXTURE_CACHE_BYTES: usize = 256 * MIB;
const GEOMETRY_UPLOAD_BYTES: usize = 8 * MIB;
const TEXTURE_UPLOAD_BYTES: usize = 16 * MIB;
pub(crate) const COVERAGE_PIXEL_BUDGET: usize = TEXTURE_UPLOAD_BYTES / 4;
// The terrain scene can split 48 patches into 96 draws. Two vertex buffers and
// the split index buffers of every 33×33 patch fit the 8 MiB geometry budget.
const MAX_GEOMETRY_UPLOADS: usize = 128;
pub(crate) const MAX_COVERAGE_UPLOADS: usize = 48;
const MAX_IMAGERY_UPLOADS: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct SceneVertex {
    /// ECEF displacement from the mesh origin, in metres.
    pub position: [f32; 3],
    /// Straight sRGBA, like the source imagery and coverage swatches.
    pub color: [u8; 4],
    /// Texture coordinates, or signed distances from a stroke centre in physical pixels.
    pub uv: [f32; 2],
    /// Dense network pick ID with zero reserved for non-targets.
    pub pick_id: u32,
    /// Half-width in 1/256 px, then black outline alpha with bit 8 marking a whisker.
    /// Both are zero for surfaces.
    pub stroke: [u16; 2],
}

#[derive(Debug)]
pub(crate) struct SceneTexture {
    pub size: [u32; 2],
    pub levels: u32,
    pub rgba: Arc<[u8]>,
}

impl SceneTexture {
    fn valid_layout(&self) -> bool {
        let [w, h] = self.size;
        (1..=extent(self.size).max_mips(wgpu::TextureDimension::D2)).contains(&self.levels)
            && (0..self.levels)
                .map(|level| u64::from((w >> level).max(1)) * u64::from((h >> level).max(1)) * 4)
                .sum::<u64>()
                == self.rgba.len() as u64
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SceneMesh {
    pub origin: [f64; 3],
    pub vertices: Arc<[SceneVertex]>,
    pub indices: Arc<[u32]>,
    pub index_range: Option<std::ops::Range<u32>>,
    pub base: Option<Arc<SceneTexture>>,
    pub overlay: Option<Arc<SceneTexture>>,
    pub obstruction: Option<Arc<SceneTexture>>,
    /// Base UVs may address a quadrant of a retained parent image. Coverage uses the mesh UVs.
    pub base_uv_transform: [f32; 4],
    pub overlay_opacity: f32,
    pub overlay_multiply: bool,
    /// Hatches approximate terrain and places it behind measured geometry.
    pub reference_surface: bool,
}

impl SceneMesh {
    pub const IDENTITY_UV: [f32; 4] = [1.0, 1.0, 0.0, 0.0];

    fn geometry_key(&self) -> GeometryKey {
        (
            self.vertices.as_ptr() as usize,
            self.indices.as_ptr() as usize,
        )
    }

    fn geometry_bytes(&self) -> usize {
        size_of::<SceneVertex>() * self.vertices.len() + size_of::<u32>() * self.indices.len()
    }

    fn same_draw(&self, other: &Self) -> bool {
        self.geometry_key() == other.geometry_key()
            && self.origin == other.origin
            && self.index_range == other.index_range
            && self.base.as_ref().map(Arc::as_ptr) == other.base.as_ref().map(Arc::as_ptr)
            && self.obstruction.as_ref().map(Arc::as_ptr)
                == other.obstruction.as_ref().map(Arc::as_ptr)
            && self.overlay.as_ref().map(Arc::as_ptr) == other.overlay.as_ref().map(Arc::as_ptr)
            && self.base_uv_transform == other.base_uv_transform
            && self.overlay_opacity == other.overlay_opacity
            && self.overlay_multiply == other.overlay_multiply
            && self.reference_surface == other.reference_surface
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct MeshUniform {
    clip_from_mesh_origin: [[f32; 4]; 4],
    base_uv_transform: [f32; 4],
    overlay_opacity: f32,
    overlay_multiply: u32,
    reference_surface: u32,
    has_base: u32,
}

type GeometryKey = (usize, usize);

struct CachedGeometry {
    // Prevent allocator address reuse while the buffers are cached. The weak handles
    // retain Arc slice allocations, so prune them after the scene releases its data.
    vertices: Weak<[SceneVertex]>,
    indices: Weak<[u32]>,
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,
    bytes: usize,
}

struct CachedTexture {
    _source: Weak<SceneTexture>,
    bind_group: wgpu::BindGroup,
    bytes: usize,
}

struct SceneTargets {
    size: [u32; 2],
    color: wgpu::TextureView,
    depth: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    rendered: Option<RenderedScene>,
}

// Keep one frame of immutable inputs alive so address comparisons are exact.
// The color target remains valid while egui repaints labels, menus or tooltips.
struct RenderedScene {
    frame: SceneFrame,
    meshes: Arc<Vec<SceneMesh>>,
    background: egui::Color32,
}

impl RenderedScene {
    fn matches(&self, next: &SceneCallback) -> bool {
        self.frame == next.frame
            && self.background == next.background
            && self.meshes.len() == next.meshes.len()
            && self
                .meshes
                .iter()
                .zip(next.meshes.iter())
                .all(|(a, b)| a.same_draw(b))
    }
}

impl SceneTargets {
    fn new(
        device: &wgpu::Device,
        size: [u32; 2],
        layout: &wgpu::BindGroupLayout,
        origin_uniform: &wgpu::Buffer,
    ) -> Self {
        let target = |label, format, usage| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: extent(size),
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage,
                    view_formats: &[],
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        let color = target(
            "3D map color",
            COLOR_FORMAT,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let depth = target(
            "3D map depth",
            DEPTH_FORMAT,
            wgpu::TextureUsages::RENDER_ATTACHMENT,
        );
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("3D map composite texture"),
            layout,
            entries: &[
                texture_binding(&color),
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: origin_uniform.as_entire_binding(),
                },
            ],
        });
        Self {
            size,
            color,
            depth,
            bind_group,
            rendered: None,
        }
    }
}

struct SceneResources {
    color_pipeline: wgpu::RenderPipeline,
    reference_pipeline: wgpu::RenderPipeline,
    composite: wgpu::RenderPipeline,
    pick_pipeline: wgpu::RenderPipeline,
    uniform_stride: usize,
    mesh_uniforms: wgpu::Buffer,
    mesh_uniform_group: wgpu::BindGroup,
    viewport_origin: wgpu::Buffer,
    composite_layout: wgpu::BindGroupLayout,
    texture_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    transparent: wgpu::BindGroup,
    targets: Option<SceneTargets>,
    pick_target: Option<wgpu::Texture>,
    pick_buffers: [PickBuffer; PICK_BUFFER_COUNT],
    prepared_generation: Option<u64>,
    geometry: LruCache<GeometryKey, CachedGeometry>,
    textures: LruCache<usize, CachedTexture>,
    geometry_bytes: usize,
    texture_bytes: usize,
}

impl SceneResources {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, target_format: wgpu::TextureFormat) -> Self {
        let uniform_size = size_of::<MeshUniform>() as u64;
        let mesh_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("3D map mesh uniform layout"),
            entries: &[uniform_layout_entry(
                0,
                wgpu::ShaderStages::VERTEX_FRAGMENT,
                uniform_size,
                true,
            )],
        });
        let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("3D map texture layout"),
            entries: &[
                texture_layout_entry(true),
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let composite_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("3D map composite layout"),
            entries: &[
                texture_layout_entry(false),
                uniform_layout_entry(1, wgpu::ShaderStages::FRAGMENT, 16, false),
            ],
        });
        let uniform_stride = (uniform_size as usize)
            .next_multiple_of(device.limits().min_uniform_buffer_offset_alignment as usize);
        let mesh_uniforms = uniform_buffer(
            device,
            "3D map mesh uniforms",
            (MAX_DRAWS * uniform_stride) as u64,
        );
        let mesh_uniform_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("3D map mesh uniforms"),
            layout: &mesh_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &mesh_uniforms,
                    offset: 0,
                    size: wgpu::BufferSize::new(uniform_size),
                }),
            }],
        });
        let viewport_origin = uniform_buffer(device, "3D map composite viewport origin", 16);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("3D map base imagery sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let transparent =
            upload_texture(device, queue, &texture_layout, &sampler, [1, 1], 1, &[0; 4]);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("3D map scene shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("scene.wgsl").into()),
        });
        let scene_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("3D map scene pipeline layout"),
            bind_group_layouts: &[
                Some(&mesh_layout),
                Some(&texture_layout),
                Some(&texture_layout),
                Some(&texture_layout),
            ],
            immediate_size: 0,
        });
        let color_pipeline = scene_pipeline(device, &scene_layout, &shader, false, true);
        let reference_pipeline = scene_pipeline(device, &scene_layout, &shader, false, false);
        let pick_pipeline = scene_pipeline(device, &scene_layout, &shader, true, true);
        let composite = composite_pipeline(device, &composite_layout, target_format);

        Self {
            color_pipeline,
            reference_pipeline,
            composite,
            pick_pipeline,
            uniform_stride,
            mesh_uniforms,
            mesh_uniform_group,
            viewport_origin,
            composite_layout,
            texture_layout,
            sampler,
            transparent,
            targets: None,
            pick_target: None,
            pick_buffers: std::array::from_fn(|_| PickBuffer::new(device)),
            prepared_generation: None,
            geometry: LruCache::new(MAX_CACHED_ENTRIES),
            textures: LruCache::new(MAX_CACHED_ENTRIES),
            geometry_bytes: 0,
            texture_bytes: 0,
        }
    }

    fn geometry(
        &mut self,
        device: &wgpu::Device,
        mesh: &SceneMesh,
        budget: &mut FrameBudget,
    ) -> Option<&CachedGeometry> {
        let key = mesh.geometry_key();
        let bytes = mesh.geometry_bytes();
        if mesh.vertices.is_empty()
            || mesh.indices.is_empty()
            || bytes > GEOMETRY_UPLOAD_BYTES
            || !budget.geometry.reserve(key, bytes)
        {
            return None;
        }
        if !self.geometry.contains(&key) {
            if !budget.geometry.upload(bytes) {
                budget.geometry_deferred = true;
                return None;
            }
            while self.geometry_bytes + bytes > GEOMETRY_CACHE_BYTES {
                let (_, removed) = self.geometry.pop_lru()?;
                self.geometry_bytes -= removed.bytes;
            }
            let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("3D map vertices"),
                usage: wgpu::BufferUsages::VERTEX,
                contents: bytemuck::cast_slice(&mesh.vertices),
            });
            let index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("3D map indices"),
                usage: wgpu::BufferUsages::INDEX,
                contents: bytemuck::cast_slice(&mesh.indices),
            });
            let entry = CachedGeometry {
                vertices: Arc::downgrade(&mesh.vertices),
                indices: Arc::downgrade(&mesh.indices),
                vertex_buffer,
                index_buffer,
                bytes,
            };
            self.geometry_bytes += bytes;
            if let Some((_, removed)) = self.geometry.push(key, entry) {
                self.geometry_bytes -= removed.bytes;
            }
        }
        self.geometry.get(&key)
    }

    fn remove_unowned_geometry(&mut self) {
        let stale: Vec<_> = self
            .geometry
            .iter()
            .filter_map(|(key, entry)| {
                (entry.vertices.strong_count() == 0 || entry.indices.strong_count() == 0)
                    .then_some(*key)
            })
            .collect();
        for key in stale {
            if let Some(entry) = self.geometry.pop(&key) {
                self.geometry_bytes -= entry.bytes;
            }
        }
    }

    fn texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        source: Option<&Arc<SceneTexture>>,
        budget: &mut FrameBudget,
    ) -> Option<wgpu::BindGroup> {
        let source = source?;
        let key = Arc::as_ptr(source) as usize;
        let bytes = source.rgba.len();
        if let Some(entry) = self.textures.get(&key) {
            return budget
                .textures
                .reserve(key, bytes)
                .then(|| entry.bind_group.clone());
        }
        let [width, height] = source.size;
        let max_size = device.limits().max_texture_dimension_2d;
        if width == 0
            || height == 0
            || width > max_size
            || height > max_size
            || bytes > TEXTURE_UPLOAD_BYTES
            || !source.valid_layout()
            || !budget.textures.reserve(key, bytes)
        {
            return None;
        }
        if !budget.textures.upload(bytes) {
            budget.textures_deferred = true;
            return None;
        }
        while self.texture_bytes + bytes > TEXTURE_CACHE_BYTES {
            let (_, removed) = self.textures.pop_lru()?;
            self.texture_bytes -= removed.bytes;
        }
        let bind_group = upload_texture(
            device,
            queue,
            &self.texture_layout,
            &self.sampler,
            source.size,
            source.levels,
            &source.rgba,
        );
        self.texture_bytes += bytes;
        let entry = CachedTexture {
            _source: Arc::downgrade(source),
            bind_group: bind_group.clone(),
            bytes,
        };
        if let Some((_, removed)) = self.textures.push(key, entry) {
            self.texture_bytes -= removed.bytes;
        }
        Some(bind_group)
    }

    fn draw(&self, pass: &mut wgpu::RenderPass<'_>, draws: &[Draw], picking: bool) {
        if !picking && draws.iter().any(|draw| draw.reference_surface) {
            pass.set_pipeline(&self.reference_pipeline);
            self.draw_layer(pass, draws, true);
        }
        pass.set_pipeline(if picking {
            &self.pick_pipeline
        } else {
            &self.color_pipeline
        });
        self.draw_layer(pass, draws, false);
    }

    fn draw_layer(&self, pass: &mut wgpu::RenderPass<'_>, draws: &[Draw], reference_surface: bool) {
        for (index, draw) in draws
            .iter()
            .enumerate()
            .filter(|(_, draw)| draw.reference_surface == reference_surface)
        {
            pass.set_bind_group(
                0,
                &self.mesh_uniform_group,
                &[(index * self.uniform_stride) as u32],
            );
            pass.set_bind_group(1, &draw.base, &[]);
            pass.set_bind_group(2, &draw.overlay, &[]);
            pass.set_bind_group(3, &draw.obstruction, &[]);
            pass.set_vertex_buffer(0, draw.vertex_buffer.slice(..));
            pass.set_index_buffer(draw.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(draw.indices.clone(), 0, 0..1);
        }
    }

    fn pick_pending(&self) -> bool {
        self.pick_buffers
            .iter()
            .any(|slot| slot.busy.load(Ordering::Acquire))
    }

    fn pick(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        draws: &[Draw],
        callback: &SceneCallback,
        request: &PickRequest,
    ) {
        let context = &callback.repaint;
        let Some(pixel) = callback.frame.physical_pixel(request.screen) else {
            request.finish(context, PickOutcome::Empty);
            return;
        };
        let Some(slot) = self
            .pick_buffers
            .iter()
            .find(|slot| !slot.busy.load(Ordering::Acquire))
        else {
            request.finish(context, PickOutcome::Retry);
            return;
        };
        let Some(targets) = &self.targets else {
            request.finish(context, PickOutcome::Failed);
            return;
        };
        let texture = self
            .pick_target
            .get_or_insert_with(|| pick_target(device, targets.size))
            .clone();
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("3D map integer pick pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &targets.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            // The full visual viewport keeps rasterization at subpixel edges identical.
            // The two attachment clears cover the pane, while rasterization and copy cover one pixel.
            pass.set_scissor_rect(pixel[0], pixel[1], 1, 1);
            self.draw(&mut pass, draws, true);
        }
        slot.read_pixel(encoder, &texture, pixel, request.clone(), context.clone());
    }
}

fn pick_target(device: &wgpu::Device, size: [u32; 2]) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("3D map integer pick IDs"),
        size: extent(size),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: PICK_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

struct CacheBudget<K> {
    reserved: HashSet<K>,
    space_left: usize,
    upload_bytes_left: usize,
    upload_count_left: usize,
}

impl<K: Copy + Eq + std::hash::Hash> CacheBudget<K> {
    fn new(space_left: usize, upload_bytes_left: usize, upload_count_left: usize) -> Self {
        Self {
            reserved: HashSet::new(),
            space_left,
            upload_bytes_left,
            upload_count_left,
        }
    }

    fn reserve(&mut self, key: K, bytes: usize) -> bool {
        if self.reserved.contains(&key) {
            return true;
        }
        let Some(space_left) = self.space_left.checked_sub(bytes) else {
            return false;
        };
        self.space_left = space_left;
        self.reserved.insert(key);
        true
    }

    fn upload(&mut self, bytes: usize) -> bool {
        let Some(bytes_left) = self.upload_bytes_left.checked_sub(bytes) else {
            return false;
        };
        if self.upload_count_left == 0 {
            return false;
        }
        self.upload_count_left -= 1;
        self.upload_bytes_left = bytes_left;
        true
    }
}

struct FrameBudget {
    geometry: CacheBudget<GeometryKey>,
    textures: CacheBudget<usize>,
    geometry_deferred: bool,
    textures_deferred: bool,
}

impl FrameBudget {
    fn new() -> Self {
        Self {
            geometry: CacheBudget::new(
                GEOMETRY_CACHE_BYTES,
                GEOMETRY_UPLOAD_BYTES,
                MAX_GEOMETRY_UPLOADS,
            ),
            textures: CacheBudget::new(
                TEXTURE_CACHE_BYTES,
                TEXTURE_UPLOAD_BYTES,
                MAX_COVERAGE_UPLOADS + MAX_IMAGERY_UPLOADS,
            ),
            geometry_deferred: false,
            textures_deferred: false,
        }
    }
}

struct Draw {
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,
    indices: std::ops::Range<u32>,
    base: wgpu::BindGroup,
    overlay: wgpu::BindGroup,
    obstruction: wgpu::BindGroup,
    reference_surface: bool,
}

#[derive(Clone)]
pub(crate) struct PickRequest {
    sequence: u64,
    screen: egui::Pos2,
    reply: SyncSender<PickResult>,
}

impl PickRequest {
    pub fn new(sequence: u64, screen: egui::Pos2) -> (Self, Receiver<PickResult>) {
        let (reply, receiver) = mpsc::sync_channel(1);
        (
            Self {
                sequence,
                screen,
                reply,
            },
            receiver,
        )
    }

    fn finish(&self, repaint: &egui::Context, outcome: PickOutcome) {
        if self
            .reply
            .try_send(PickResult {
                sequence: self.sequence,
                outcome,
            })
            .is_ok()
        {
            repaint.request_repaint();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PickResult {
    pub sequence: u64,
    pub outcome: PickOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PickOutcome {
    Hit(u32),
    Empty,
    Retry,
    Failed,
}

struct PickBuffer {
    buffer: wgpu::Buffer,
    busy: Arc<AtomicBool>,
}

impl PickBuffer {
    fn new(device: &wgpu::Device) -> Self {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("3D map pick staging buffer"),
            size: u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            buffer,
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    fn read_pixel(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::Texture,
        [x, y]: [u32; 2],
        request: PickRequest,
        repaint: egui::Context,
    ) {
        self.busy.store(true, Ordering::Release);
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: target,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
                    rows_per_image: Some(1),
                },
            },
            extent([1, 1]),
        );
        let buffer = self.buffer.clone();
        let busy = Arc::clone(&self.busy);
        encoder.map_buffer_on_submit(&self.buffer, wgpu::MapMode::Read, 0..4, move |result| {
            let outcome = if result.is_ok() {
                let id = buffer
                    .slice(0..4)
                    .get_mapped_range()
                    .ok()
                    .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
                buffer.unmap();
                match id {
                    Some(0) => PickOutcome::Empty,
                    Some(id) => PickOutcome::Hit(id),
                    None => PickOutcome::Failed,
                }
            } else {
                PickOutcome::Failed
            };
            busy.store(false, Ordering::Release);
            request.finish(&repaint, outcome);
        });
    }
}

/// Validate the pipelines on eframe's device and register the single main-pane renderer.
pub(crate) fn install(render_state: &egui_wgpu::RenderState) -> Result<(), String> {
    let adapter = &render_state.adapter;
    let required_usage = [
        (
            COLOR_FORMAT,
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST,
        ),
        (DEPTH_FORMAT, wgpu::TextureUsages::RENDER_ATTACHMENT),
        (
            render_state.target_format,
            wgpu::TextureUsages::RENDER_ATTACHMENT,
        ),
        (
            PICK_FORMAT,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        ),
    ];
    for (format, usages) in required_usage {
        if !adapter
            .get_texture_format_features(format)
            .allowed_usages
            .contains(usages)
        {
            return Err(format!(
                "The GPU does not support {format:?} for the 3D map."
            ));
        }
    }
    let resources = validated_resources(
        &render_state.device,
        &render_state.queue,
        render_state.target_format,
    )?;
    render_state
        .renderer
        .write()
        .callback_resources
        .insert(resources);
    Ok(())
}

pub(crate) fn supports_target_size([width, height]: [u32; 2], max_side: u32) -> bool {
    (1..=max_side).contains(&width)
        && (1..=max_side).contains(&height)
        && u64::from(width) * u64::from(height) <= MAX_TARGET_PIXELS
}

fn validated_resources(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    target_format: wgpu::TextureFormat,
) -> Result<SceneResources, String> {
    let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let resources = SceneResources::new(device, queue, target_format);
    let _probe = SceneTargets::new(
        device,
        [1, 1],
        &resources.composite_layout,
        &resources.viewport_origin,
    );
    let _pick_probe = pick_target(device, [1, 1]);
    if let Some(error) = pollster::block_on(error_scope.pop()) {
        return Err(format!("The GPU could not initialize the 3D map. {error}"));
    }
    Ok(resources)
}

pub(crate) fn paint_callback(
    frame: SceneFrame,
    meshes: Vec<SceneMesh>,
    background: egui::Color32,
    repaint: egui::Context,
    pick: Option<PickRequest>,
) -> egui::PaintCallback {
    egui_wgpu::Callback::new_paint_callback(
        frame.rect,
        SceneCallback {
            frame,
            meshes: Arc::new(meshes),
            background,
            repaint,
            pick,
        },
    )
}

/// Drop pane-sized targets and retained scene data when the main map returns to 2D.
pub(crate) fn clear_callback(rect: egui::Rect) -> egui::PaintCallback {
    egui_wgpu::Callback::new_paint_callback(rect, ClearSceneCallback)
}

struct ClearSceneCallback;

impl egui_wgpu::CallbackTrait for ClearSceneCallback {
    fn prepare(
        &self,
        _device: &wgpu::Device,
        _queue: &wgpu::Queue,
        _screen: &egui_wgpu::ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        if let Some(scene) = callback_resources.get_mut::<SceneResources>() {
            scene.targets = None;
            scene.pick_target = None;
            scene.geometry.clear();
            scene.textures.clear();
            scene.geometry_bytes = 0;
            scene.texture_bytes = 0;
            scene.prepared_generation = None;
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        _pass: &mut wgpu::RenderPass<'static>,
        _callback_resources: &egui_wgpu::CallbackResources,
    ) {
    }
}

struct SceneCallback {
    frame: SceneFrame,
    meshes: Arc<Vec<SceneMesh>>,
    background: egui::Color32,
    repaint: egui::Context,
    pick: Option<PickRequest>,
}

impl egui_wgpu::CallbackTrait for SceneCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        screen: &egui_wgpu::ScreenDescriptor,
        encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(resources) = callback_resources.get_mut::<SceneResources>() else {
            if let Some(request) = &self.pick {
                request.finish(&self.repaint, PickOutcome::Failed);
            }
            return Vec::new();
        };
        if resources.pick_pending() {
            let _ = device.poll(wgpu::PollType::Poll);
        }
        resources.prepared_generation = None;
        let viewport = egui::epaint::ViewportInPixels::from_points(
            &self.frame.rect,
            screen.pixels_per_point,
            screen.size_in_pixels,
        );
        if self.frame.resized(&viewport, screen.pixels_per_point) {
            if let Some(request) = &self.pick {
                request.finish(&self.repaint, PickOutcome::Retry);
            }
            self.repaint.request_repaint();
            return Vec::new();
        }
        let size = self.frame.physical_size;
        let max_size = device.limits().max_texture_dimension_2d;
        if !supports_target_size(size, max_size) {
            if let Some(request) = &self.pick {
                request.finish(&self.repaint, PickOutcome::Failed);
            }
            return Vec::new();
        }
        if resources
            .targets
            .as_ref()
            .is_none_or(|targets| targets.size != size)
        {
            resources.targets = Some(SceneTargets::new(
                device,
                size,
                &resources.composite_layout,
                &resources.viewport_origin,
            ));
            resources.pick_target = None;
        }

        if let Some(targets) = &mut resources.targets {
            if self.pick.is_none()
                && targets
                    .rendered
                    .as_ref()
                    .is_some_and(|scene| scene.matches(self))
            {
                resources.prepared_generation = Some(self.frame.generation);
                if resources.pick_pending() {
                    self.repaint
                        .request_repaint_after(Duration::from_millis(16));
                }
                return Vec::new();
            }
            targets.rendered = None;
        }
        resources.remove_unowned_geometry();

        let mut budget = FrameBudget::new();
        let mut draws = Vec::with_capacity(self.meshes.len().min(MAX_DRAWS));
        let mut uniforms = Vec::with_capacity(draws.capacity() * resources.uniform_stride);
        let meshes = self.meshes.iter().take(MAX_DRAWS);
        // Adaptive RF masks together fit in one frame's upload budget.
        // Reserve and upload that set before incoming imagery consumes the shared budget,
        // so a new legend, hover data, and GPU mask do not expose different generations.
        let overlays: Vec<_> = meshes
            .clone()
            .map(|mesh| resources.texture(device, queue, mesh.overlay.as_ref(), &mut budget))
            .collect();
        budget.textures.upload_count_left =
            budget.textures.upload_count_left.min(MAX_IMAGERY_UPLOADS);
        for (mesh, overlay) in meshes.zip(overlays) {
            let Some(geometry) = resources.geometry(device, mesh, &mut budget) else {
                continue;
            };
            let vertex_buffer = geometry.vertex_buffer.clone();
            let index_buffer = geometry.index_buffer.clone();
            let base = resources
                .texture(device, queue, mesh.base.as_ref(), &mut budget)
                .unwrap_or_else(|| resources.transparent.clone());
            let obstruction = resources
                .texture(device, queue, mesh.obstruction.as_ref(), &mut budget)
                .unwrap_or_else(|| resources.transparent.clone());
            let overlay = overlay.unwrap_or_else(|| resources.transparent.clone());
            draws.push(Draw {
                vertex_buffer,
                index_buffer,
                indices: mesh
                    .index_range
                    .clone()
                    .unwrap_or(0..mesh.indices.len() as u32),
                base,
                overlay,
                obstruction,
                reference_surface: mesh.reference_surface,
            });
            let uniform = MeshUniform {
                clip_from_mesh_origin: self.frame.clip_from_mesh_origin(mesh.origin),
                base_uv_transform: mesh.base_uv_transform,
                overlay_opacity: if mesh.overlay.is_some() {
                    mesh.overlay_opacity.clamp(0.0, 1.0)
                } else {
                    0.0
                },
                overlay_multiply: u32::from(mesh.overlay_multiply),
                reference_surface: u32::from(mesh.reference_surface),
                has_base: u32::from(mesh.base.is_some()),
            };
            uniforms.extend_from_slice(bytemuck::bytes_of(&uniform));
            uniforms.resize(draws.len() * resources.uniform_stride, 0);
        }
        if budget.geometry_deferred || budget.textures_deferred {
            self.repaint.request_repaint();
        }
        if !uniforms.is_empty() {
            queue.write_buffer(&resources.mesh_uniforms, 0, &uniforms);
        }
        let [left, top] = self.frame.physical_origin;
        queue.write_buffer(
            &resources.viewport_origin,
            0,
            bytemuck::bytes_of(&[left, top, 0, 0]),
        );

        let Some(targets) = &resources.targets else {
            return Vec::new();
        };
        let [r, g, b, a] = self
            .background
            .to_array()
            .map(|byte| f64::from(byte) / 255.0);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("3D map render pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &targets.color,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color { r, g, b, a }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &targets.depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0.0),
                    store: wgpu::StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        resources.draw(&mut pass, &draws, false);
        drop(pass);
        if !budget.geometry_deferred
            && !budget.textures_deferred
            && draws.len() == self.meshes.len()
            && let Some(targets) = &mut resources.targets
        {
            targets.rendered = Some(RenderedScene {
                frame: self.frame.clone(),
                meshes: Arc::clone(&self.meshes),
                background: self.background,
            });
        }
        if let Some(request) = &self.pick {
            if budget.geometry_deferred {
                request.finish(&self.repaint, PickOutcome::Retry);
            } else {
                resources.pick(device, encoder, &draws, self, request);
            }
        }
        if resources.pick_pending() {
            self.repaint
                .request_repaint_after(Duration::from_millis(16));
        }
        resources.prepared_generation = Some(self.frame.generation);
        Vec::new()
    }

    fn paint(
        &self,
        info: egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(resources) = callback_resources.get::<SceneResources>() else {
            return;
        };
        let Some(targets) = resources.targets.as_ref() else {
            return;
        };
        if resources.prepared_generation != Some(self.frame.generation)
            || self
                .frame
                .resized(&info.viewport_in_pixels(), info.pixels_per_point)
        {
            return;
        }
        // egui already set the rounded viewport and a scissor from the shape's clip rect.
        pass.set_pipeline(&resources.composite);
        pass.set_bind_group(0, &targets.bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

fn scene_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    picking: bool,
    writes_depth: bool,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("3D map scene pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("scene_vertex"),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<SceneVertex>() as u64,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![0 => Float32x3, 1 => Unorm8x4, 2 => Float32x2, 3 => Uint32, 4 => Uint16x2],
            })],
            compilation_options: Default::default(),
        },
        primitive: Default::default(),
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(writes_depth),
            depth_compare: Some(wgpu::CompareFunction::Greater),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(if picking { "pick_fragment" } else { "scene_fragment" }),
            targets: &[Some(wgpu::ColorTargetState {
                format: if picking { PICK_FORMAT } else { COLOR_FORMAT },
                blend: (!picking).then_some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn composite_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    target_format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("3D map composite shader"),
        source: wgpu::ShaderSource::Wgsl(include_str!("composite.wgsl").into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("3D map composite pipeline layout"),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("3D map composite pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("composite_vertex"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some(if target_format.is_srgb() {
                "composite_srgb"
            } else {
                "composite_gamma"
            }),
            targets: &[Some(wgpu::ColorTargetState {
                format: target_format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn upload_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    size: [u32; 2],
    levels: u32,
    rgba: &[u8],
) -> wgpu::BindGroup {
    let extent = extent(size);
    let texture = device.create_texture_with_data(
        queue,
        &wgpu::TextureDescriptor {
            label: Some("3D map material texture"),
            size: extent,
            mip_level_count: levels,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: COLOR_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        },
        wgpu::util::TextureDataOrder::MipMajor,
        rgba,
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("3D map material texture"),
        layout,
        entries: &[
            texture_binding(&view),
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

fn extent([width, height]: [u32; 2]) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

fn uniform_buffer(device: &wgpu::Device, label: &str, size: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn texture_layout_entry(filterable: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn uniform_layout_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    size: u64,
    has_dynamic_offset: bool,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset,
            min_binding_size: wgpu::BufferSize::new(size),
        },
        count: None,
    }
}

fn texture_binding(view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding: 0,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::terrain::GeoPoint;
    use crate::map::scene_3d::camera::{SceneCamera, ViewAnchor};

    const SCREEN: [u32; 2] = [64, 64];
    const DPI: f32 = 1.5;
    const SKY: egui::Color32 = egui::Color32::from_rgb(128, 70, 210);

    fn point(x: f32, y: f32) -> egui::Pos2 {
        egui::pos2(x / DPI, y / DPI)
    }

    #[test]
    fn target_size_caps_gpu_allocation_at_sixteen_megapixels() {
        assert!(supports_target_size([3840, 2160], 8192));
        assert!(supports_target_size([4096, 4096], 8192));
        assert!(!supports_target_size([4097, 4096], 8192));
        assert!(!supports_target_size([4096, 1], 4095));
        assert!(!supports_target_size([0, 512], 8192));
    }

    fn fixture_mesh<const N: usize>(
        frame: &SceneFrame,
        points: [(f32, f32, f64); N],
        color: [u8; 4],
        indices: &[u32],
        pick_id: u32,
    ) -> SceneMesh {
        let origin = frame.eye();
        let vertices = points.map(|(x, y, depth)| {
            let world = frame.world_at_depth(point(x, y), depth);
            SceneVertex {
                position: std::array::from_fn(|axis| (world[axis] - origin[axis]) as f32),
                color,
                uv: [0.5, 0.5],
                pick_id,
                stroke: [0; 2],
            }
        });
        SceneMesh {
            origin,
            vertices: Arc::from(vertices),
            indices: Arc::from(indices),
            base: None,
            overlay: None,
            obstruction: None,
            base_uv_transform: SceneMesh::IDENTITY_UV,
            index_range: None,
            overlay_opacity: 1.0,
            overlay_multiply: false,
            reference_surface: false,
        }
    }

    #[test]
    fn scene_callback_composes_depth_and_swatches_inside_a_clipped_hidpi_pane() {
        let _hardware = crate::engine::gpu::hardware_test_guard();
        // Reproduce the Windows hosted runner's software path on GPU-equipped hosts.
        let software = cfg!(windows) && std::env::var_os("RIDGECAST_TEST_WARP").is_some();
        let Some((device, queue)) = pollster::block_on(async {
            let mut options = wgpu::InstanceDescriptor::new_without_display_handle();
            if software {
                options.backends = wgpu::Backends::DX12;
            }
            let instance = wgpu::Instance::new(options);
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    force_fallback_adapter: software,
                    ..Default::default()
                })
                .await
                .ok()?;
            eprintln!("3D scene fixture uses {:?}", adapter.get_info());
            adapter
                .request_device(&wgpu::DeviceDescriptor::default())
                .await
                .ok()
        }) else {
            assert!(!software, "Requested DX12 software adapter is unavailable");
            eprintln!("Skipping 3D scene GPU fixture because there is no compatible adapter");
            return;
        };

        let viewport = egui::Rect::from_min_max(egui::pos2(4.25, 6.25), egui::pos2(38.5, 39.5));
        let clip = egui::Rect::from_min_max(point(9.0, 8.0), point(57.0, 60.0));
        let camera = SceneCamera::new(ViewAnchor {
            center: GeoPoint {
                lat: 47.1,
                lon: -121.9,
            },
            zoom: 11.0,
        });
        let frame = camera.frame(viewport, DPI, SCREEN, 1).unwrap();
        let mut ridge = fixture_mesh(
            &frame,
            [
                (23.0, 20.0, 850.0),
                (33.0, 20.0, 750.0),
                (42.0, 20.0, 850.0),
                (23.0, 43.0, 850.0),
                (33.0, 43.0, 750.0),
                (42.0, 43.0, 850.0),
            ],
            [128, 128, 128, 255],
            &[0, 3, 1, 1, 3, 4, 1, 4, 2, 2, 4, 5],
            0,
        );
        ridge.overlay = Some(Arc::new(SceneTexture {
            levels: 1,
            size: [1, 1],
            rgba: Arc::from([200, 200, 200, 180]),
        }));
        ridge.overlay_opacity = 0.5;
        let rear = fixture_mesh(
            &frame,
            [
                (12.0, 29.0, 1000.0),
                (53.0, 29.0, 1000.0),
                (12.0, 30.0, 1000.0),
                (53.0, 30.0, 1000.0),
            ],
            [231, 28, 37, 255],
            &[0, 2, 1, 1, 2, 3],
            11,
        );
        let front = fixture_mesh(
            &frame,
            [
                (12.0, 36.0, 600.0),
                (53.0, 36.0, 600.0),
                (12.0, 37.0, 600.0),
                (53.0, 37.0, 600.0),
            ],
            [21, 197, 59, 255],
            &[0, 2, 1, 1, 2, 3],
            21,
        );
        let mut swatch = egui::Mesh::default();
        swatch.add_colored_rect(
            egui::Rect::from_min_max(point(30.0, 38.0), point(35.0, 43.0)),
            SKY,
        );

        for format in [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ] {
            let errors = device.push_error_scope(wgpu::ErrorFilter::Validation);
            let mut renderer =
                egui_wgpu::Renderer::new(&device, format, egui_wgpu::RendererOptions::PREDICTABLE);
            renderer
                .callback_resources
                .insert(validated_resources(&device, &queue, format).unwrap());
            renderer.update_texture(
                &device,
                &queue,
                egui::TextureId::default(),
                &egui::epaint::ImageDelta::full(
                    egui::ColorImage::filled([1, 1], egui::Color32::WHITE),
                    egui::TextureOptions::NEAREST,
                ),
            );
            for (multiply, gray, position, expected_pick) in [
                (false, 153, point(32.5, 29.5), PickOutcome::Empty),
                (true, 118, point(16.5, 29.5), PickOutcome::Hit(11)),
                (true, 118, point(35.5, 36.5), PickOutcome::Hit(21)),
            ] {
                ridge.overlay_multiply = multiply;
                let (pick, receive_pick) = PickRequest::new(110, position);
                let callback = paint_callback(
                    frame.clone(),
                    vec![ridge.clone(), rear.clone(), front.clone()],
                    SKY,
                    egui::Context::default(),
                    Some(pick),
                );
                let jobs = [
                    egui::ClippedPrimitive {
                        clip_rect: clip,
                        primitive: egui::epaint::Primitive::Callback(callback),
                    },
                    egui::ClippedPrimitive {
                        clip_rect: clip,
                        primitive: egui::epaint::Primitive::Mesh(swatch.clone()),
                    },
                ];
                let pixels = draw_and_read(&device, &queue, format, &mut renderer, &jobs);
                assert_eq!(
                    receive_pick.try_recv().unwrap(),
                    PickResult {
                        sequence: 110,
                        outcome: expected_pick
                    }
                );
                let pixel = |x: usize, y: usize| &pixels[4 * (y * SCREEN[0] as usize + x)..][..4];
                assert_eq!(pixel(7, 42), [0, 0, 0, 255], "shape scissor");
                assert_eq!(pixel(12, 8), [0, 0, 0, 255], "callback viewport");
                assert_eq!(
                    pixel(54, 55),
                    SKY.to_array(),
                    "scene background at pane edge"
                );
                assert_eq!(pixel(32, 40), SKY.to_array(), "egui paints over the scene");
                assert_eq!(
                    pixel(16, 29),
                    [231, 28, 37, 255],
                    "rear line is visible outside the ridge"
                );
                assert_eq!(
                    pixel(35, 36),
                    [21, 197, 59, 255],
                    "front line crosses the ridge"
                );
                let occluded = pixel(32, 29);
                assert!(
                    occluded[..3]
                        .iter()
                        .all(|channel| channel.abs_diff(gray) <= 1),
                    "ridge occludes the rear line with multiply {multiply} and pixel {occluded:?}"
                );
            }
            // A full-opacity obstruction texel replaces terrain below RF fill.
            // Transparent and unknown-ground texels preserve the original color.
            for (alpha, expected) in [(255, [97_u8, 194, 111]), (0, [153; 3])] {
                let mut tinted = ridge.clone();
                tinted.overlay_multiply = false;
                tinted.obstruction = Some(Arc::new(SceneTexture {
                    levels: 1,
                    size: [1, 1],
                    rgba: Arc::from([40, 190, 62, alpha]),
                }));
                let callback = paint_callback(
                    frame.clone(),
                    vec![tinted],
                    SKY,
                    egui::Context::default(),
                    None,
                );
                let jobs = [egui::ClippedPrimitive {
                    clip_rect: clip,
                    primitive: egui::epaint::Primitive::Callback(callback),
                }];
                let pixels = draw_and_read(&device, &queue, format, &mut renderer, &jobs);
                let start = 4 * (29 * SCREEN[0] as usize + 32);
                let actual = &pixels[start..start + 3];
                assert!(
                    actual
                        .iter()
                        .zip(expected)
                        .all(|(channel, value)| channel.abs_diff(value) <= 1),
                    "DSM alpha {alpha} gave {actual:?}"
                );
            }
            let scene = renderer.callback_resources.get::<SceneResources>().unwrap();
            assert_eq!(scene.targets.as_ref().unwrap().size, [52, 50]);
            assert_eq!(scene.geometry.len(), 3, "material changes retain geometry");
            assert!(scene.pick_target.is_some());
            check_reciprocal_links(&device, &queue, format, &mut renderer, &frame, clip);
            let child = |indices, rgba| {
                let mut patch = ridge.clone();
                patch.index_range = Some(indices);
                patch.base = Some(Arc::new(SceneTexture {
                    levels: 1,
                    size: [1, 1],
                    rgba: Arc::from(rgba),
                }));
                patch.overlay = None;
                patch
            };
            let split_basemap = [egui::ClippedPrimitive {
                clip_rect: clip,
                primitive: egui::epaint::Primitive::Callback(paint_callback(
                    frame.clone(),
                    vec![
                        child(0..6, [240, 20, 40, 255]),
                        child(6..12, [20, 220, 60, 255]),
                    ],
                    SKY,
                    egui::Context::default(),
                    None,
                )),
            }];
            let pixels = draw_and_read(&device, &queue, format, &mut renderer, &split_basemap);
            let rgb = |x| &pixels[4 * (24 * SCREEN[0] as usize + x)..][..3];
            assert!(rgb(25)[0] > rgb(25)[1] * 3);
            assert!(rgb(39)[1] > rgb(39)[0] * 3);
            // Evict the buffers. Repainting the same scene should only composite
            // its existing color target, even with an unrelated egui repaint.
            let scene = renderer
                .callback_resources
                .get_mut::<SceneResources>()
                .unwrap();
            scene.geometry.clear();
            scene.geometry_bytes = 0;
            let second = draw_and_read(&device, &queue, format, &mut renderer, &split_basemap);
            assert_eq!(pixels, second);
            assert!(
                renderer
                    .callback_resources
                    .get::<SceneResources>()
                    .unwrap()
                    .geometry
                    .is_empty()
            );
            // An upload-limited frame must retry even with an unchanged camera.
            let mut streaming = Vec::new();
            for _ in 0..MAX_IMAGERY_UPLOADS {
                streaming.push(child(0..6, [240, 20, 40, 255]));
            }
            streaming.push(child(6..12, [20, 220, 60, 255]));
            let streaming_view = [egui::ClippedPrimitive {
                clip_rect: clip,
                primitive: egui::epaint::Primitive::Callback(paint_callback(
                    frame.clone(),
                    streaming,
                    SKY,
                    egui::Context::default(),
                    None,
                )),
            }];
            let first = draw_and_read(&device, &queue, format, &mut renderer, &streaming_view);
            let offset = 4 * (24 * SCREEN[0] as usize + 39);
            assert_eq!(
                &first[offset..offset + 3],
                &[95, 99, 93],
                "neutral terrain while imagery uploads"
            );
            let complete = draw_and_read(&device, &queue, format, &mut renderer, &streaming_view);
            assert_eq!(&complete[offset..offset + 3], rgb(39));
            // A highly minified checkerboard should resolve to a stable gray.
            let mut distant = ridge.clone();
            distant.overlay = None;
            let image = image::RgbaImage::from_fn(256, 256, |x, y| {
                let v = if (x + y) % 2 == 0 { 0 } else { 255 };
                image::Rgba([v, v, v, 255])
            });
            distant.base = Some(Arc::new(crate::map::scene_3d::imagery::imagery_texture(
                image,
            )));
            for (i, vertex) in Arc::make_mut(&mut distant.vertices).iter_mut().enumerate() {
                vertex.uv = [(i % 3) as f32 * 0.5, (i / 3) as f32];
            }
            let distant_view = [egui::ClippedPrimitive {
                clip_rect: clip,
                primitive: egui::epaint::Primitive::Callback(paint_callback(
                    frame.clone(),
                    vec![distant],
                    SKY,
                    egui::Context::default(),
                    None,
                )),
            }];
            let pixels = draw_and_read(&device, &queue, format, &mut renderer, &distant_view);
            for x in 25..40 {
                let channel = pixels[4 * (24 * SCREEN[0] as usize + x)];
                assert!(
                    channel.abs_diff(64) <= 1,
                    "minified sample {x} was {channel}"
                );
            }
            let mut transparent_ridge = ridge.clone();
            transparent_ridge.base = Some(Arc::new(SceneTexture {
                levels: 1,
                size: [1, 1],
                rgba: Arc::from([0; 4]),
            }));
            transparent_ridge.overlay = None;
            let (request, reply) = PickRequest::new(111, point(32.5, 29.5));
            let transparent_basemap = [egui::ClippedPrimitive {
                clip_rect: clip,
                primitive: egui::epaint::Primitive::Callback(paint_callback(
                    frame.clone(),
                    vec![transparent_ridge, rear.clone()],
                    SKY,
                    egui::Context::default(),
                    Some(request),
                )),
            }];
            let pixels =
                draw_and_read(&device, &queue, format, &mut renderer, &transparent_basemap);
            let offset = 4 * (29 * SCREEN[0] as usize + 32);
            assert_eq!(pixels[offset..offset + 4], [95, 99, 93, 255]);
            assert_eq!(reply.try_recv().unwrap().outcome, PickOutcome::Empty);
            let mut reference = fixture_mesh(
                &frame,
                [
                    (12.0, 23.0, 500.0),
                    (22.0, 23.0, 500.0),
                    (12.0, 48.0, 500.0),
                    (22.0, 48.0, 500.0),
                ],
                [180, 180, 180, 255],
                &[0, 2, 1, 1, 2, 3],
                0,
            );
            reference.reference_surface = true;
            let (request, reply) = PickRequest::new(112, point(16.5, 29.5));
            let reference_over_link = [egui::ClippedPrimitive {
                clip_rect: clip,
                primitive: egui::epaint::Primitive::Callback(paint_callback(
                    frame.clone(),
                    vec![rear.clone(), reference],
                    SKY,
                    egui::Context::default(),
                    Some(request),
                )),
            }];
            let pixels =
                draw_and_read(&device, &queue, format, &mut renderer, &reference_over_link);
            let pixel = |y: usize| &pixels[4 * (y * SCREEN[0] as usize + 16)..][..4];
            assert_eq!(
                pixel(29),
                [231, 28, 37, 255],
                "reference draws behind measured scene data"
            );
            assert!((33..47).all(|y| pixel(y) != SKY.to_array()));
            assert!(
                (33..47).any(|y| pixel(y) != pixel(39)),
                "reference is visibly hatched"
            );
            assert_eq!(reply.try_recv().unwrap().outcome, PickOutcome::Hit(11));
            let (jobs, replies): (Vec<_>, Vec<_>) = (0..=PICK_BUFFER_COUNT)
                .map(|sequence| {
                    let (request, replies) = PickRequest::new(sequence as u64, point(16.5, 29.5));
                    let callback = paint_callback(
                        frame.clone(),
                        vec![ridge.clone(), rear.clone(), front.clone()],
                        SKY,
                        egui::Context::default(),
                        Some(request),
                    );
                    (
                        egui::ClippedPrimitive {
                            clip_rect: clip,
                            primitive: egui::epaint::Primitive::Callback(callback),
                        },
                        replies,
                    )
                })
                .unzip();
            // egui prepares all four callbacks before submission. The fourth pick must
            // wait until submitted work maps and releases a staging buffer.
            draw_and_read(&device, &queue, format, &mut renderer, &jobs);
            for (sequence, reply) in replies.iter().enumerate() {
                let outcome = if sequence < PICK_BUFFER_COUNT {
                    PickOutcome::Hit(11)
                } else {
                    PickOutcome::Retry
                };
                assert_eq!(
                    reply.try_recv().unwrap(),
                    PickResult {
                        sequence: sequence as u64,
                        outcome
                    }
                );
            }
            let clear = [egui::ClippedPrimitive {
                clip_rect: clip,
                primitive: egui::epaint::Primitive::Callback(clear_callback(viewport)),
            }];
            draw_and_read(&device, &queue, format, &mut renderer, &clear);
            let scene = renderer.callback_resources.get::<SceneResources>().unwrap();
            assert!(
                scene.targets.is_none()
                    && scene.pick_target.is_none()
                    && scene.geometry.is_empty()
                    && scene.textures.is_empty()
            );
            assert!(pollster::block_on(errors.pop()).is_none());
        }
    }

    fn check_reciprocal_links(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        renderer: &mut egui_wgpu::Renderer,
        frame: &SceneFrame,
        clip: egui::Rect,
    ) {
        use crate::map::scene_3d::network::{SceneTarget, StrokeGeometry};
        let mut links = StrokeGeometry::new(frame);
        let a = frame.world_at_depth(point(10.0, 30.25), 500.0);
        let b = frame.world_at_depth(point(55.0, 30.25), 800.0);
        for (source, target, ends, color) in [
            (1, 2, [a, b], egui::Color32::RED),
            (2, 1, [b, a], egui::Color32::GREEN),
        ] {
            links.add_link(
                frame,
                ends,
                [7.0; 2],
                [
                    egui::Stroke::new(4.0, egui::Color32::from_black_alpha(150)),
                    egui::Stroke::new(2.0, color),
                ],
                SceneTarget::Link { source, target },
            );
        }
        let (mesh, _, _) = links.finish();
        let mesh = mesh.unwrap();
        for (row, outcome) in [
            (34, PickOutcome::Hit(1)),
            (25, PickOutcome::Hit(2)),
            (31, PickOutcome::Empty),
        ] {
            let (request, reply) = PickRequest::new(120, point(37.5, row as f32 + 0.5));
            let jobs = [egui::ClippedPrimitive {
                clip_rect: clip,
                primitive: egui::epaint::Primitive::Callback(paint_callback(
                    frame.clone(),
                    vec![mesh.clone()],
                    SKY,
                    egui::Context::default(),
                    Some(request),
                )),
            }];
            let pixels = draw_and_read(device, queue, format, renderer, &jobs);
            let pixel = |y: usize| &pixels[4 * (y * SCREEN[0] as usize + 37)..][..4];
            assert_eq!(pixel(34), egui::Color32::RED.to_array());
            assert_eq!(pixel(25), egui::Color32::GREEN.to_array());
            assert_eq!(pixel(30), SKY.to_array(), "gap between opposite directions");
            assert_ne!(
                pixel(31),
                SKY.to_array(),
                "faint fringe beyond the pick boundary"
            );
            // At 150% scale the red shaft ends at 36.25 and its casing at
            // 37.75. Both boundary pixels should contain fractional coverage.
            assert!(
                pixel(36)[0] > pixel(37)[0] && pixel(36)[0] < 255,
                "shaft edge {:?}",
                pixel(36)
            );
            assert!(
                pixel(37)[1] > pixel(36)[1] && pixel(37)[1] < SKY.g(),
                "outline edge {:?}",
                pixel(37)
            );
            assert_eq!(reply.try_recv().unwrap().outcome, outcome);
        }
    }

    fn draw_and_read(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        renderer: &mut egui_wgpu::Renderer,
        jobs: &[egui::ClippedPrimitive],
    ) -> Vec<u8> {
        let descriptor = egui_wgpu::ScreenDescriptor {
            size_in_pixels: SCREEN,
            pixels_per_point: DPI,
        };
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("3D map composition fixture"),
            size: extent(SCREEN),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("3D map fixture readback"),
            size: u64::from(SCREEN[0] * SCREEN[1] * 4),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        assert!(
            renderer
                .update_buffers(device, queue, &mut encoder, jobs, &descriptor)
                .is_empty()
        );
        {
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("3D map fixture egui pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            renderer.render(&mut pass.forget_lifetime(), jobs, &descriptor);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * SCREEN[0]),
                    rows_per_image: Some(SCREEN[1]),
                },
            },
            extent(SCREEN),
        );
        queue.submit(Some(encoder.finish()));
        let (send, receive) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                send.send(result).unwrap();
            });
        crate::map::wait_for_gpu_readback(device, receive);
        let pixels = readback.slice(..).get_mapped_range().unwrap().to_vec();
        readback.unmap();
        pixels
    }
}
