use super::*;
use egui_wgpu::CallbackTrait;

fn meshes() -> Vec<egui::Mesh> {
    [
        [(2.125, 3.25), (28.75, 5.375), (11.25, 29.5)],
        [(9.625, 1.25), (30.5, 24.125), (4.25, 22.875)],
    ]
    .into_iter()
    .enumerate()
    .map(|(i, points)| egui::Mesh {
        vertices: points
            .into_iter()
            .enumerate()
            .map(|(j, (x, y))| egui::epaint::Vertex {
                pos: egui::pos2(x, y),
                uv: egui::pos2(0.125, 0.875),
                color: egui::Color32::from_rgba_unmultiplied(
                    20 + i as u8 * 41,
                    80 + j as u8 * 51,
                    160,
                    70 + j as u8 * 63,
                ),
            })
            .collect(),
        indices: if i == 0 { vec![2, 0, 1] } else { vec![0, 2, 1] },
        texture_id: egui::TextureId::default(),
    })
    .collect()
}

fn rect() -> egui::Rect {
    egui::Rect::from_min_max(egui::pos2(0.125, -2.5), egui::pos2(32.375, 33.75))
}

fn revisions(vertices: usize, topology: usize) -> VectorRevisions {
    VectorRevisions { vertices, topology }
}

// Original interleaved packing loop from before callback retention. It is an
// independent numerical oracle for packing, not a second cache implementation.
fn original_pack(meshes: &[egui::Mesh], rect: egui::Rect) -> Arc<PackedVectorMesh> {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for mesh in meshes {
        let vertex_base = vertices.len() as u32;
        vertices.extend(mesh.vertices.iter().map(|vertex| {
            let x = ((vertex.pos.x - rect.min.x) / rect.width()) * 2.0 - 1.0;
            let y = 1.0 - ((vertex.pos.y - rect.min.y) / rect.height()) * 2.0;
            MultiplyVertex {
                position: [x, y],
                color: vertex.color.to_srgba_unmultiplied(),
            }
        }));
        indices.extend(mesh.indices.iter().map(|index| vertex_base + index));
    }
    Arc::new(PackedVectorMesh {
        vertices: vertices.into(),
        indices: indices.into(),
    })
}

fn assert_packed(actual: &PackedVectorMesh, expected: &PackedVectorMesh) {
    assert_eq!(
        bytemuck::cast_slice::<_, u8>(&actual.vertices),
        bytemuck::cast_slice::<_, u8>(&expected.vertices)
    );
    assert_eq!(actual.indices, expected.indices);
}

fn cached_callback(cache: &VectorCallbackCache) -> MultiplyVectorCallback {
    let cached = cache.cached.as_ref().unwrap();
    MultiplyVectorCallback {
        key: cached.key.layer,
        packed: cached.packed.clone(),
    }
}

#[test]
fn stable_callback_returns_before_visiting_or_packing_meshes() {
    let meshes = meshes();
    let mut cache = VectorCallbackCache::default();
    let first = cache
        .get_or_create(3, revisions(10, 5), rect(), meshes.iter())
        .unwrap();
    for _ in 0..100 {
        let repeated = cache
            .get_or_create(
                3,
                revisions(10, 5),
                rect(),
                std::iter::once_with(|| -> &egui::Mesh {
                    panic!("stable callback visited geometry")
                }),
            )
            .unwrap();
        assert!(Arc::ptr_eq(&first.callback, &repeated.callback));
    }
    assert_packed(
        &cache.cached.as_ref().unwrap().packed,
        &original_pack(&meshes, rect()),
    );
    assert_eq!(
        &*cache.cached.as_ref().unwrap().packed.indices,
        &[2, 0, 1, 3, 5, 4]
    );
}

#[test]
fn vertex_and_topology_changes_reuse_only_the_unchanged_payload() {
    let mut meshes = meshes();
    let mut cache = VectorCallbackCache::default();
    cache.get_or_create(3, revisions(1, 1), rect(), meshes.iter());
    let original = cache.cached.as_ref().unwrap().packed.clone();
    for mesh in &mut meshes {
        for vertex in &mut mesh.vertices {
            vertex.pos.x = 7.375 + (vertex.pos.x - 5.125) * 1.125;
            vertex.color = vertex.color.gamma_multiply(0.8);
        }
    }
    cache.get_or_create(3, revisions(2, 1), rect(), meshes.iter());
    let moved = cache.cached.as_ref().unwrap().packed.clone();
    assert!(!Arc::ptr_eq(&original.vertices, &moved.vertices));
    assert!(Arc::ptr_eq(&original.indices, &moved.indices));
    assert_packed(&moved, &original_pack(&meshes, rect()));

    meshes[1].indices.swap(0, 1);
    cache.get_or_create(3, revisions(2, 2), rect(), meshes.iter());
    let reordered = cache.cached.as_ref().unwrap().packed.clone();
    assert!(Arc::ptr_eq(&moved.vertices, &reordered.vertices));
    assert!(!Arc::ptr_eq(&moved.indices, &reordered.indices));
    assert_packed(&reordered, &original_pack(&meshes, rect()));

    meshes[0].vertices[0].pos.y += 0.125;
    cache.get_or_create(3, revisions(3, 3), rect(), meshes.iter());
    let replacement = cache.cached.as_ref().unwrap().packed.clone();
    assert!(!Arc::ptr_eq(&reordered.vertices, &replacement.vertices));
    assert!(!Arc::ptr_eq(&reordered.indices, &replacement.indices));
    assert_packed(&replacement, &original_pack(&meshes, rect()));
}

#[test]
fn full_rect_and_layer_identity_invalidate_without_repacking_topology() {
    let meshes = meshes();
    let mut cache = VectorCallbackCache::default();
    let base = rect();
    let mut changed = [base; 4];
    changed[0].min.x = f32::from_bits(base.min.x.to_bits() + 1);
    changed[1].min.y -= 0.25;
    changed[2].max.x += 1.25;
    changed[3].max.y -= 0.375;
    cache.get_or_create(3, revisions(1, 1), base, meshes.iter());
    let indices = cache.cached.as_ref().unwrap().packed.indices.clone();
    for rect in changed {
        let previous = cache.cached.as_ref().unwrap().paint.clone();
        let old_vertices = Arc::downgrade(&cache.cached.as_ref().unwrap().packed.vertices);
        cache.get_or_create(3, revisions(1, 1), rect, meshes.iter());
        assert!(!Arc::ptr_eq(
            &previous.callback,
            &cache.cached.as_ref().unwrap().paint.callback
        ));
        drop(previous);
        assert!(
            old_vertices.upgrade().is_none(),
            "obsolete CPU vertex buffer retained"
        );
        assert!(Arc::ptr_eq(
            &indices,
            &cache.cached.as_ref().unwrap().packed.indices
        ));
        assert_packed(
            &cache.cached.as_ref().unwrap().packed,
            &original_pack(&meshes, rect),
        );
    }
    let packed = cache.cached.as_ref().unwrap().packed.clone();
    let previous = cache.cached.as_ref().unwrap().paint.clone();
    cache.get_or_create(4, revisions(1, 1), changed[3], meshes.iter());
    assert!(!Arc::ptr_eq(
        &previous.callback,
        &cache.cached.as_ref().unwrap().paint.callback
    ));
    assert!(Arc::ptr_eq(
        &packed.vertices,
        &cache.cached.as_ref().unwrap().packed.vertices
    ));
    assert!(Arc::ptr_eq(
        &packed.indices,
        &cache.cached.as_ref().unwrap().packed.indices
    ));
}

#[test]
fn multi_mesh_rebasing_observes_vertex_counts_even_for_empty_indices() {
    let mut meshes = meshes();
    meshes.insert(
        1,
        egui::Mesh {
            vertices: meshes[0].vertices[..2].to_vec(),
            indices: Vec::new(),
            texture_id: egui::TextureId::default(),
        },
    );
    let mut cache = VectorCallbackCache::default();
    cache.get_or_create(3, revisions(1, 1), rect(), meshes.iter());
    assert_eq!(
        &*cache.cached.as_ref().unwrap().packed.indices,
        &[2, 0, 1, 5, 7, 6]
    );
    assert_packed(
        &cache.cached.as_ref().unwrap().packed,
        &original_pack(&meshes, rect()),
    );
}

#[test]
fn empty_and_reset_callbacks_release_retained_payloads() {
    let meshes = meshes();
    let mut cache = VectorCallbackCache::default();
    cache.get_or_create(3, revisions(1, 1), rect(), meshes.iter());
    let vertices = Arc::downgrade(&cache.cached.as_ref().unwrap().packed.vertices);
    let indices = Arc::downgrade(&cache.cached.as_ref().unwrap().packed.indices);
    assert!(
        cache
            .get_or_create(3, revisions(2, 2), rect(), std::iter::empty())
            .is_none()
    );
    assert!(vertices.upgrade().is_none());
    assert!(indices.upgrade().is_none());
    cache.get_or_create(3, revisions(3, 3), rect(), meshes.iter());
    assert!(
        cache
            .get_or_create(3, revisions(3, 3), egui::Rect::ZERO, meshes.iter())
            .is_none()
    );
    assert!(cache.cached.is_none());
}

fn device() -> Option<(wgpu::Device, wgpu::Queue)> {
    pollster::block_on(async {
        let instance = wgpu::Instance::default();
        let adapter = match instance
            .request_adapter(&wgpu::RequestAdapterOptions::default())
            .await
        {
            Ok(adapter) => adapter,
            Err(error) => {
                println!("PA02 GPU SKIP: no adapter: {error}");
                return None;
            }
        };
        println!("PA02 GPU adapter: {:?}", adapter.get_info());
        match adapter
            .request_device(&wgpu::DeviceDescriptor::default())
            .await
        {
            Ok(device) => Some(device),
            Err(error) => {
                println!("PA02 GPU SKIP: no device: {error}");
                None
            }
        }
    })
}

fn render_pixels(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    resources: &mut egui_wgpu::CallbackResources,
    callback: &MultiplyVectorCallback,
    rect: egui::Rect,
    pixels_per_point: f32,
) -> Vec<u8> {
    read_pixels(device, queue, |encoder, target| {
        callback.prepare(
            device,
            queue,
            &egui_wgpu::ScreenDescriptor {
                size_in_pixels: [64, 64],
                pixels_per_point,
            },
            encoder,
            resources,
        );
        let mut pass = pixel_pass(encoder, target);
        let info = egui::PaintCallbackInfo {
            viewport: rect,
            clip_rect: rect,
            pixels_per_point,
            screen_size_px: [64, 64],
        };
        let viewport = info.viewport_in_pixels();
        let clip = info.clip_rect_in_pixels();
        pass.set_viewport(
            viewport.left_px as f32,
            viewport.top_px as f32,
            viewport.width_px as f32,
            viewport.height_px as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(
            clip.left_px as u32,
            clip.top_px as u32,
            clip.width_px as u32,
            clip.height_px as u32,
        );
        callback.paint(info, &mut pass, resources);
    })
}

const PIXEL_BACKGROUND: [f64; 3] = [0.8, 0.7, 0.6];

fn pixel_pass(
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
) -> wgpu::RenderPass<'static> {
    encoder
        .begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("overlay pixel comparison"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: PIXEL_BACKGROUND[0],
                        g: PIXEL_BACKGROUND[1],
                        b: PIXEL_BACKGROUND[2],
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        })
        .forget_lifetime()
}

fn read_pixels(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    paint: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::TextureView),
) -> Vec<u8> {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("PA02 pixel fixture"),
        size: wgpu::Extent3d {
            width: 64,
            height: 64,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("PA02 pixel readback"),
        size: 64 * 256,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    paint(&mut encoder, &target);
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256),
                rows_per_image: Some(64),
            },
        },
        wgpu::Extent3d {
            width: 64,
            height: 64,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));
    let (tx, rx) = std::sync::mpsc::channel();
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            tx.send(result).unwrap();
        });
    crate::map::wait_for_gpu_readback(device, rx);
    let bytes = readback.slice(..).get_mapped_range().unwrap().to_vec();
    readback.unmap();
    bytes
}

#[test]
fn gpu_normal_and_multiply_cover_the_full_opacity_range() {
    let _hardware = crate::engine::gpu::hardware_test_guard();
    let Some((device, queue)) = device() else {
        return;
    };
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut renderer =
        egui_wgpu::Renderer::new(&device, format, egui_wgpu::RendererOptions::PREDICTABLE);
    renderer
        .callback_resources
        .insert(MultiplyResources::new(&device, format));
    renderer.update_texture(
        &device,
        &queue,
        egui::TextureId::default(),
        &egui::epaint::ImageDelta::full(
            egui::ColorImage::filled([1, 1], egui::Color32::WHITE),
            egui::TextureOptions::NEAREST,
        ),
    );
    let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
    let descriptor = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [64, 64],
        pixels_per_point: 1.0,
    };
    let mut cache = VectorCallbackCache::default();
    let rgb = [227, 26, 28];
    for mode in crate::display::OverlayBlendMode::ALL {
        for alpha in [0, 128, 255] {
            let mut mesh = egui::Mesh::default();
            mesh.add_colored_rect(
                viewport.shrink(8.0),
                egui::Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], alpha),
            );
            let multiply = mode == crate::display::OverlayBlendMode::Multiply;
            let primitive = if multiply {
                let callback = cache
                    .get_or_create(
                        3,
                        revisions(alpha as usize, 1),
                        viewport,
                        [&mesh].into_iter(),
                    )
                    .unwrap();
                egui::epaint::Primitive::Callback(callback)
            } else {
                egui::epaint::Primitive::Mesh(mesh)
            };
            let jobs = [egui::ClippedPrimitive {
                clip_rect: viewport,
                primitive,
            }];
            let pixels = read_pixels(&device, &queue, |encoder, target| {
                let commands =
                    renderer.update_buffers(&device, &queue, encoder, &jobs, &descriptor);
                assert!(commands.is_empty());
                renderer.render(&mut pixel_pass(encoder, target), &jobs, &descriptor);
            });
            let center = &pixels[(32 * 64 + 30) * 4..][..4];
            let weight = f64::from(alpha) / 255.0;
            for (channel, background) in PIXEL_BACKGROUND.into_iter().enumerate() {
                let fill = f64::from(rgb[channel]) / 255.0;
                let full_strength = if multiply { background * fill } else { fill };
                let expected =
                    ((background * (1.0 - weight) + full_strength * weight) * 255.0).round() as u8;
                assert!(
                    center[channel].abs_diff(expected) <= 2,
                    "{mode:?} at alpha {alpha}: pixel {center:?}, channel {channel} expected {expected}"
                );
            }
            assert_eq!(center[3], 255);
        }
    }
}

#[test]
fn gpu_buffers_reuse_indices_and_cached_pixels_match_original_packing() {
    let _hardware = crate::engine::gpu::hardware_test_guard();
    let Some((device, queue)) = device() else {
        return;
    };
    let errors = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let mut resources = egui_wgpu::CallbackResources::default();
    resources.insert(MultiplyResources::new(
        &device,
        wgpu::TextureFormat::Rgba8Unorm,
    ));
    let mut meshes = meshes();
    let mut cache = VectorCallbackCache::default();
    cache.get_or_create(3, revisions(1, 1), rect(), meshes.iter());
    let callback = cached_callback(&cache);
    callback.prepare_buffers(&device, resources.get_mut::<MultiplyResources>().unwrap());
    let initial = &resources.get::<MultiplyResources>().unwrap().vectors[&3];
    let (vertices, indices) = (initial.vertex_buffer.clone(), initial.index_buffer.clone());
    callback.prepare_buffers(&device, resources.get_mut::<MultiplyResources>().unwrap());
    let repeated = &resources.get::<MultiplyResources>().unwrap().vectors[&3];
    assert_eq!(vertices, repeated.vertex_buffer);
    assert_eq!(indices, repeated.index_buffer);
    for mesh in &mut meshes {
        for vertex in &mut mesh.vertices {
            vertex.pos.x += 1.125;
        }
    }
    cache.get_or_create(3, revisions(2, 1), rect(), meshes.iter());
    let moved = cached_callback(&cache);
    moved.prepare_buffers(&device, resources.get_mut::<MultiplyResources>().unwrap());
    let resident = &resources.get::<MultiplyResources>().unwrap().vectors[&3];
    assert_ne!(vertices, resident.vertex_buffer);
    assert_eq!(
        indices, resident.index_buffer,
        "pan uploaded unchanged GPU indices"
    );
    let moved_vertices = resident.vertex_buffer.clone();
    meshes[1].indices.swap(0, 1);
    cache.get_or_create(3, revisions(2, 2), rect(), meshes.iter());
    let reordered = cached_callback(&cache);
    reordered.prepare_buffers(&device, resources.get_mut::<MultiplyResources>().unwrap());
    let resident = &resources.get::<MultiplyResources>().unwrap().vectors[&3];
    assert_eq!(
        moved_vertices, resident.vertex_buffer,
        "topology-only change uploaded vertices"
    );
    assert_ne!(indices, resident.index_buffer);
    let old_indices = resident.index_buffer.clone();

    for (rect, dpi) in [
        (rect(), 1.0),
        (rect(), 1.5),
        (
            egui::Rect::from_min_max(egui::pos2(-4.5, 2.25), egui::pos2(34.25, 31.75)),
            2.0,
        ),
    ] {
        cache.get_or_create(3, revisions(2, 2), rect, meshes.iter());
        let current = cached_callback(&cache);
        let baseline = MultiplyVectorCallback {
            key: 4,
            packed: original_pack(&meshes, rect),
        };
        let actual = render_pixels(&device, &queue, &mut resources, &current, rect, dpi);
        let expected = render_pixels(&device, &queue, &mut resources, &baseline, rect, dpi);
        assert_eq!(actual, expected, "pixels differ at dpi {dpi}");
        assert!(
            actual
                .as_chunks::<4>()
                .0
                .iter()
                .any(|rgba| rgba != &actual[..4]),
            "fixture rendered no geometry"
        );
    }
    resources.insert(MultiplyResources::new(
        &device,
        wgpu::TextureFormat::Rgba8Unorm,
    ));
    reordered.prepare_buffers(&device, resources.get_mut::<MultiplyResources>().unwrap());
    let restored = &resources.get::<MultiplyResources>().unwrap().vectors[&3];
    assert_ne!(
        old_indices, restored.index_buffer,
        "renderer reset reused a prior resource buffer"
    );
    assert_ne!(moved_vertices, restored.vertex_buffer);
    assert!(pollster::block_on(errors.pop()).is_none());
    println!(
        "PA02 GPU PASS: unchanged buffers reused; pan replaced only vertices; topology-only edit replaced only indices; renderer recreation uploaded both; 3 full pixel readbacks match original packing, including clipped and DPI-scaled views."
    );
}

#[test]
fn gpu_retirement_releases_layers_after_their_cpu_topology_is_dropped() {
    let _hardware = crate::engine::gpu::hardware_test_guard();
    let Some((device, _queue)) = device() else {
        return;
    };
    let mut resources = MultiplyResources::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    {
        let mut cache = VectorCallbackCache::default();
        cache.get_or_create(3, revisions(1, 1), rect(), meshes().iter());
        cached_callback(&cache).prepare_buffers(&device, &mut resources);
        assert_eq!(resources.vectors.len(), 1);
    }
    let mut cache = VectorCallbackCache::default();
    cache.get_or_create(4, revisions(2, 2), rect(), meshes().iter());
    cached_callback(&cache).prepare_buffers(&device, &mut resources);
    assert!(!resources.vectors.contains_key(&3));
    assert!(resources.vectors.contains_key(&4));
    println!("PA02 GPU PASS: retired layer buffers evicted on next vector prepare.");
}
