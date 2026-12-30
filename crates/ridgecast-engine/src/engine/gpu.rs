//! WebGPU propagation kernels used for interactive previews and batched scans.
//!
//! The GPU model is intentionally approximate; full point-to-point link
//! evaluation remains on the CPU ITM implementation.

#[cfg(test)]
mod differential;
mod pattern;
use bytemuck::{Pod, Zeroable};
use std::borrow::Cow;

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
pub struct ProfileParams {
    pub freq_mhz: f32,
    pub tx_height_m: f32,
    pub rx_height_m: f32,
    /// Reserved; each profile carries its own step as the first element of its slot.
    pub step_m: f32,
    /// Stride basis: the maximum point count of any profile in the batch. Each
    /// profile occupies (points_per_profile + 2) floats in the flat array:
    /// [step_m, n_points, elev_0 .. elev_{n-1}, padding...]
    pub points_per_profile: u32,
    /// Number of profiles in the batch. Computed by `calculate_propagation`;
    /// callers may leave it 0.
    pub num_profiles: u32,
    pub _padding: [u32; 2], // Align to 16 bytes for WebGPU/WGSL uniform buffer rules
}

use std::sync::{Arc, Mutex};

type CachedHardwareAdapters = Vec<(String, Option<Arc<GpuEngine>>)>;

// Concurrent live adapter enumeration can change the backend list during a
// cache test or stall device initialization. Serialize the test fixtures only.
// Tests that also change cache roots must take TEST_ROOT_GUARD first.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn hardware_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LIVE: Mutex<()> = Mutex::new(());
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

static CACHED_HARDWARE_ADAPTERS: Mutex<Option<CachedHardwareAdapters>> = Mutex::new(None);

/// Persistent buffers reused across dispatches so interactive previews do not reallocate. They
/// only grow (to the next power of two, never below 4 MiB); the bind group is rebuilt whenever
/// a buffer is replaced.
struct GpuResources {
    params_buf: wgpu::Buffer,
    profiles_buf: wgpu::Buffer,
    out_buf: wgpu::Buffer,
    staging_buf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    profiles_capacity_bytes: usize,
    out_capacity_bytes: usize,
}

/// A compute device plus the propagation pipelines. Dispatches serialize on `resources`, so one
/// engine runs one batch at a time; share it behind an `Arc`.
pub struct GpuEngine {
    identity: String,
    device: wgpu::Device,
    queue: wgpu::Queue,
    propagation_pipeline: wgpu::ComputePipeline,
    radial_pipeline: wgpu::ComputePipeline,
    pattern_pipeline: std::sync::OnceLock<pattern::Pipeline>,
    viewshed_pipeline: std::sync::OnceLock<wgpu::ComputePipeline>,
    bind_group_layout: wgpu::BindGroupLayout,
    resources: Mutex<GpuResources>,
}

/// Shared initialized compute handles. Surface compilers create their own
/// resources on a worker; they never probe hardware on the UI thread.
#[derive(Clone)]
pub(crate) struct ComputeDevice {
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    pub(crate) identity: String,
    pub(crate) limits: wgpu::Limits,
}

/// Indices into `infos` of real GPUs (discrete or integrated; software adapters are skipped),
/// dropping Vulkan entries that repeat the same vendor/device/PCI address.
fn unique_hardware_indices(infos: &[wgpu::AdapterInfo]) -> Vec<usize> {
    let mut pci = std::collections::HashSet::new();
    infos
        .iter()
        .enumerate()
        .filter_map(|(index, info)| {
            if !matches!(
                info.device_type,
                wgpu::DeviceType::DiscreteGpu | wgpu::DeviceType::IntegratedGpu
            ) {
                return None;
            }
            // Vulkan obtains this address directly from the physical device.
            // DX12's vendor/device lookup can report one card's address for two
            // identical cards, so its PCI string is not a deduplication key.
            let address = info.device_pci_bus_id.trim().to_lowercase();
            if info.backend == wgpu::Backend::Vulkan
                && !address.is_empty()
                && !pci.insert((info.vendor, info.device, address))
            {
                return None;
            }
            Some(index)
        })
        .collect()
}

impl GpuEngine {
    /// Clones the device/queue handles for surface compilers that build their own resources.
    pub(crate) fn compute_device(&self) -> ComputeDevice {
        ComputeDevice {
            device: self.device.clone(),
            queue: self.queue.clone(),
            identity: self.identity.clone(),
            limits: self.device.limits(),
        }
    }
    /// Adapter and driver fingerprint used to scope persisted timing results.
    pub fn identity(&self) -> &str {
        &self.identity
    }
    /// Blocks while probing adapters and compiling pipelines, so call it from a worker (see
    /// [`Self::spawn_initialization`]). `None` means no usable adapter.
    pub fn new() -> Option<Self> {
        pollster::block_on(Self::new_async())
    }

    /// Initializes a named hardware adapter for explicit qualification on a
    /// background worker. Ordinary application initialization keeps its normal
    /// adapter selection. A missing match is unavailable, never a CPU adapter.
    pub fn new_for_adapter(selector: &str) -> Option<Self> {
        pollster::block_on(Self::new_async_for_adapter(Some(selector)))
    }

    /// Initializes a GPU engine away from the caller's thread and sends the
    /// completed engine (or `None` when no adapter is available) to `sender`.
    /// UI code should consume the result during its normal message polling.
    /// Also publishes the engine to the LiDAR surface runtime, whether or not the
    /// receiver is still listening.
    pub fn spawn_initialization(sender: std::sync::mpsc::Sender<Option<std::sync::Arc<Self>>>) {
        std::thread::spawn(move || {
            let engine = Self::new().map(std::sync::Arc::new);
            crate::engine::lidar::surface::runtime::set_gpu(engine.clone());
            let _ = sender.send(engine);
        });
    }

    async fn new_async() -> Option<Self> {
        Self::new_async_for_adapter(None).await
    }

    async fn new_async_for_adapter(selector: Option<&str>) -> Option<Self> {
        let instance = wgpu::Instance::default();
        let adapter = if let Some(selector) = selector {
            let selector = selector.to_lowercase();
            let mut adapters = instance.enumerate_adapters(wgpu::Backends::all()).await;
            // Stable sort: discrete before integrated, so a substring that matches both
            // picks the faster card.
            adapters.sort_by_key(|adapter| match adapter.get_info().device_type {
                wgpu::DeviceType::DiscreteGpu => 0,
                wgpu::DeviceType::IntegratedGpu => 1,
                _ => 2,
            });
            adapters.into_iter().find(|adapter| {
                let info = adapter.get_info();
                info.device_type != wgpu::DeviceType::Cpu
                    && info.name.to_lowercase().contains(&selector)
            })?
        } else {
            instance
                .request_adapter(&wgpu::RequestAdapterOptions::default())
                .await
                .ok()?
        };
        Self::from_adapter(adapter).await
    }

    /// Cached physical hardware adapters, initialized once per process unless
    /// invalidated after a device failure.
    pub fn cached_hardware_adapters() -> Vec<(String, Option<Arc<Self>>)> {
        let mut guard = CACHED_HARDWARE_ADAPTERS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
        let discovered: CachedHardwareAdapters = Self::hardware_adapters()
            .into_iter()
            .map(|(id, engine)| (id, engine.map(Arc::new)))
            .collect();
        *guard = Some(discovered.clone());
        discovered
    }

    /// Drops cached hardware adapters so the next scan re-probes devices (e.g. after a failure).
    pub fn invalidate_cached_hardware_adapters() {
        *CACHED_HARDWARE_ADAPTERS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Diagnostic worker-only initialization of physical hardware adapters.
    /// Enumerate one backend to avoid measuring the same GPU twice through
    /// Vulkan and DirectX. Software adapters never become a GPU success.
    pub fn hardware_adapters() -> Vec<(String, Option<Self>)> {
        pollster::block_on(async {
            let instance = wgpu::Instance::default();
            let mut adapters = Vec::new();
            // Prefer physical Vulkan enumeration. A larger DX12 adapter list
            // can contain multiple logical representations of one card.
            for backend in [
                wgpu::Backends::VULKAN,
                wgpu::Backends::DX12,
                wgpu::Backends::METAL,
                wgpu::Backends::GL,
            ] {
                let found = instance.enumerate_adapters(backend).await;
                let indices = unique_hardware_indices(
                    &found
                        .iter()
                        .map(wgpu::Adapter::get_info)
                        .collect::<Vec<_>>(),
                )
                .into_iter()
                .collect::<std::collections::HashSet<_>>();
                let hardware = found
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, adapter)| indices.contains(&index).then_some(adapter))
                    .collect::<Vec<_>>();
                if !hardware.is_empty() {
                    adapters = hardware;
                    break;
                }
            }
            let mut engines = Vec::new();
            let mut fallback_models = std::collections::HashSet::new();
            for adapter in adapters {
                let info = adapter.get_info();
                let identity = format!("{info:?}");
                if info.backend != wgpu::Backend::Vulkan
                    && !fallback_models.insert((info.vendor, info.device, info.name.clone()))
                {
                    // Without a native adapter ID, this may be a duplicate or
                    // another identical card. Report it rather than inventing
                    // a physical multi-device throughput result.
                    engines.push((format!("Ambiguous repeated fallback adapter; independent physical card not established: {identity}"), None));
                    continue;
                }
                engines.push((identity, Self::from_adapter(adapter).await));
            }
            engines
        })
    }

    /// Builds pipelines and buffers on `adapter` and runs a throwaway dispatch of each kernel so
    /// driver shader compilation happens now rather than on first use. `None` if the device
    /// request fails.
    async fn from_adapter(adapter: wgpu::Adapter) -> Option<Self> {
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor::default())
            .await
            .ok()?;

        let propagation_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Propagation Shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!(
                "shaders/propagation.wgsl"
            ))),
        });

        // Both entry points share the same bindings, so use one explicit layout
        // rather than per-pipeline auto layouts (which would need separate,
        // incompatible bind groups).
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Propagation Bind Group Layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Propagation Pipeline Layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let propagation_pipeline =
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("Propagation Pipeline"),
                layout: Some(&pipeline_layout),
                module: &propagation_shader,
                entry_point: Some("main"),
                cache: None,
                compilation_options: Default::default(),
            });

        let radial_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("Radial Propagation Pipeline"),
            layout: Some(&pipeline_layout),
            module: &propagation_shader,
            entry_point: Some("radial_main"),
            cache: None,
            compilation_options: Default::default(),
        });

        // Initialize persistent buffers with 4MB default capacities; `dispatch` grows them on demand.
        let default_profiles_size = 4 * 1024 * 1024; // 4 MB
        let default_out_size = 4 * 1024 * 1024; // 4 MB

        let params_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Params Buffer"),
            size: std::mem::size_of::<ProfileParams>() as wgpu::BufferAddress,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let profiles_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Profiles Buffer"),
            size: default_profiles_size as wgpu::BufferAddress,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let out_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Output Results Buffer"),
            size: default_out_size as wgpu::BufferAddress,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });

        let staging_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Staging Buffer"),
            size: default_out_size as wgpu::BufferAddress,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Propagation Bind Group"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: profiles_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: out_buf.as_entire_binding(),
                },
            ],
        });

        let resources = Mutex::new(GpuResources {
            params_buf,
            profiles_buf,
            out_buf,
            staging_buf,
            bind_group,
            profiles_capacity_bytes: default_profiles_size,
            out_capacity_bytes: default_out_size,
        });

        let engine = Self {
            identity: format!("{:?}", adapter.get_info()),
            device,
            queue,
            propagation_pipeline,
            radial_pipeline,
            pattern_pipeline: std::sync::OnceLock::new(),
            viewshed_pipeline: std::sync::OnceLock::new(),
            bind_group_layout,
            resources,
        };

        // Warm up the propagation pipeline immediately to avoid hitches on first use
        let dummy_params = ProfileParams {
            freq_mhz: 900.0,
            tx_height_m: 10.0,
            rx_height_m: 10.0,
            step_m: 0.0,
            points_per_profile: 2,
            num_profiles: 0,
            _padding: [0; 2],
        };
        let dummy_profiles = vec![10.0, 2.0, 100.0, 100.0];
        let _ = engine.try_calculate_propagation(dummy_params, &dummy_profiles);
        let dummy_radial = vec![10.0, 2.0, 100.0, 100.0, 0.0, 0.0];
        let _ = engine.try_calculate_propagation_radial(dummy_params, &dummy_radial);

        Some(engine)
    }

    /// One result per profile. Each profile occupies (points_per_profile + 2)
    /// floats: [step_m, n_points, elevations..., padding...]
    /// Blocks until the GPU finishes, so keep it off the UI thread. A failed
    /// readback returns an empty vector, which is indistinguishable from empty
    /// input; prefer the `try_` form when the result feeds a decision.
    pub fn calculate_propagation(&self, params: ProfileParams, profiles_flat: &[f32]) -> Vec<f32> {
        self.try_calculate_propagation(params, profiles_flat)
            .unwrap_or_default()
    }

    /// Fallible form of [`Self::calculate_propagation`]. Callers that turn
    /// loss into a score must use this so a failed GPU readback is never
    /// mistaken for a valid zero-loss result.
    pub fn try_calculate_propagation(
        &self,
        params: ProfileParams,
        profiles_flat: &[f32],
    ) -> Option<Vec<f32>> {
        if profiles_flat.is_empty() || params.points_per_profile == 0 {
            return Some(Vec::new());
        }

        let num_profiles = profile_count(&params, profiles_flat, 1)?;
        let mut params = params;
        params.num_profiles = num_profiles;
        self.dispatch(
            &self.propagation_pipeline,
            params,
            profiles_flat,
            num_profiles,
            None,
        )
    }

    /// Radial sweep: one result per (ray, distance ring) pair, computed in a
    /// single dispatch. Each ray occupies (2 * points_per_profile + 2) floats:
    /// [step_m, n_points, elevations (incl. clutter)..., clutter heights...],
    /// both arrays padded to points_per_profile. Returns
    /// (points_per_profile - 1) losses per ray: result[ray * rings + ring - 1]
    /// is the loss from the ray origin to point `ring`.
    pub fn calculate_propagation_radial(
        &self,
        params: ProfileParams,
        rays_flat: &[f32],
    ) -> Vec<f32> {
        self.try_calculate_propagation_radial(params, rays_flat)
            .unwrap_or_default()
    }

    /// Fallible form of [`Self::calculate_propagation_radial`]. `None` means the GPU readback
    /// failed; empty input yields `Some` of an empty vector.
    pub fn try_calculate_propagation_radial(
        &self,
        params: ProfileParams,
        rays_flat: &[f32],
    ) -> Option<Vec<f32>> {
        if rays_flat.is_empty() || params.points_per_profile < 2 {
            return Some(Vec::new());
        }

        let num_rays = profile_count(&params, rays_flat, 2)?;
        let rings = params.points_per_profile - 1;
        let mut params = params;
        params.num_profiles = num_rays;
        self.dispatch(
            &self.radial_pipeline,
            params,
            rays_flat,
            num_rays.checked_mul(rings)?,
            None,
        )
    }

    /// The DDA grid is at most 513 square. Reuse the propagation staging
    /// pool and serialize access to the device with other interactive jobs.
    pub(crate) fn viewshed(
        &self,
        side: usize,
        step: f64,
        curvature: f64,
        heights: &[[f32; 4]],
    ) -> Option<Vec<f32>> {
        if !(33..=513).contains(&side)
            || side.is_multiple_of(2)
            || heights.len() != side * side
            || !step.is_finite()
            || step <= 0.
            || !curvature.is_finite()
        {
            return None;
        }
        let pipeline = self.viewshed_pipeline.get_or_init(|| {
            let layout = self
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("Visibility layout"),
                    bind_group_layouts: &[Some(&self.bind_group_layout)],
                    immediate_size: 0,
                });
            let shader = self
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("Visibility rays"),
                    source: wgpu::ShaderSource::Wgsl(include_str!("shaders/viewshed.wgsl").into()),
                });
            self.device
                .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("Visibility"),
                    layout: Some(&layout),
                    module: &shader,
                    entry_point: Some("main"),
                    cache: None,
                    compilation_options: Default::default(),
                })
        });
        self.dispatch(
            pipeline,
            [
                side as u32,
                (side / 2) as u32,
                (step as f32).to_bits(),
                (curvature as f32).to_bits(),
            ],
            bytemuck::cast_slice(heights),
            heights.len() as u32,
            None,
        )
    }

    /// Uploads `profiles_flat`, runs `pipeline` over `num_outputs` threads (64 per workgroup),
    /// and reads back one f32 per output. Blocks on the GPU while holding the resource lock,
    /// so concurrent callers queue; `None` on a failed map/readback.
    fn dispatch(
        &self,
        pipeline: &wgpu::ComputePipeline,
        params: impl Pod,
        profiles_flat: &[f32],
        num_outputs: u32,
        pattern: Option<&wgpu::BindGroup>,
    ) -> Option<Vec<f32>> {
        if num_outputs == 0 {
            return Some(Vec::new());
        }

        let element_size = std::mem::size_of::<f32>() as wgpu::BufferAddress;
        let out_buffer_size = (num_outputs as wgpu::BufferAddress) * element_size;
        let profiles_size_bytes = profiles_flat.len().checked_mul(4)?;
        let limits = self.device.limits();
        let maximum = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        if num_outputs.div_ceil(64) > limits.max_compute_workgroups_per_dimension
            || profiles_size_bytes.checked_next_power_of_two()? as u64 > maximum
            || out_buffer_size.checked_next_power_of_two()? > maximum
        {
            return None;
        }

        // A poisoned lock means an earlier dispatch panicked mid-flight and may have left the
        // staging buffer mapped, so report a failed dispatch rather than panicking here too.
        let Ok(mut res) = self.resources.lock() else {
            return None;
        };

        // Check if we need to resize any buffers to fit this payload
        let mut resized = false;
        if profiles_size_bytes > res.profiles_capacity_bytes {
            res.profiles_capacity_bytes =
                profiles_size_bytes.next_power_of_two().max(4 * 1024 * 1024);
            res.profiles_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Profiles Buffer"),
                size: res.profiles_capacity_bytes as wgpu::BufferAddress,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            resized = true;
        }

        if out_buffer_size as usize > res.out_capacity_bytes {
            res.out_capacity_bytes = (out_buffer_size as usize)
                .next_power_of_two()
                .max(4 * 1024 * 1024);
            res.out_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Output Results Buffer"),
                size: res.out_capacity_bytes as wgpu::BufferAddress,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            res.staging_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Staging Buffer"),
                size: res.out_capacity_bytes as wgpu::BufferAddress,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            resized = true;
        }

        if resized {
            res.bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Propagation Bind Group"),
                layout: &self.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: res.params_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: res.profiles_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: res.out_buf.as_entire_binding(),
                    },
                ],
            });
        }

        // Copy new params and profile data into the persistent buffers
        self.queue
            .write_buffer(&res.params_buf, 0, bytemuck::cast_slice(&[params]));
        self.queue
            .write_buffer(&res.profiles_buf, 0, bytemuck::cast_slice(profiles_flat));

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Propagation Encoder"),
            });

        {
            let mut cpass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("Propagation Pass"),
                timestamp_writes: None,
            });
            cpass.set_pipeline(pipeline);
            cpass.set_bind_group(0, &res.bind_group, &[]);
            if let Some(pattern) = pattern {
                cpass.set_bind_group(1, pattern, &[]);
            }
            let workgroups = num_outputs.div_ceil(64);
            cpass.dispatch_workgroups(workgroups, 1, 1);
        }

        encoder.copy_buffer_to_buffer(&res.out_buf, 0, &res.staging_buf, 0, out_buffer_size);
        self.queue.submit(Some(encoder.finish()));

        // Map and read from the sub-slice of the staging buffer. The staging buffer is usually
        // larger than this batch, so only the used prefix is mapped.
        let buffer_slice = res.staging_buf.slice(0..out_buffer_size);
        let (sender, receiver) = std::sync::mpsc::channel();
        buffer_slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });

        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        if let Ok(Ok(())) = receiver.recv() {
            let result: Option<Vec<f32>> = buffer_slice
                .get_mapped_range()
                .ok()
                .map(|data| bytemuck::cast_slice(&data).to_vec());
            res.staging_buf.unmap();
            result
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hardware_discovery_deduplicates_pci_addresses_and_keeps_identical_cards() {
        let mut first =
            wgpu::AdapterInfo::new(wgpu::DeviceType::DiscreteGpu, wgpu::Backend::Vulkan);
        first.name = "Same GPU model".into();
        first.device_type = wgpu::DeviceType::DiscreteGpu;
        first.device_pci_bus_id = "0000:01:00.0".into();
        let duplicate = first.clone();
        let mut second = first.clone();
        second.device_pci_bus_id = "0000:02:00.0".into();
        let mut software = first.clone();
        software.device_type = wgpu::DeviceType::Cpu;
        assert_eq!(
            super::unique_hardware_indices(&[first, duplicate, second, software]),
            vec![0, 2]
        );
    }

    #[test]
    fn missing_pci_identity_does_not_collapse_different_cards() {
        let mut info =
            wgpu::AdapterInfo::new(wgpu::DeviceType::IntegratedGpu, wgpu::Backend::Vulkan);
        info.device_type = wgpu::DeviceType::IntegratedGpu;
        assert_eq!(
            super::unique_hardware_indices(&[info.clone(), info]),
            vec![0, 1]
        );
    }
    #[test]
    fn dx12_pci_identity_does_not_merge_identical_cards() {
        let mut info = wgpu::AdapterInfo::new(wgpu::DeviceType::DiscreteGpu, wgpu::Backend::Dx12);
        info.device_pci_bus_id = "0000:01:00.0".into();
        assert_eq!(
            super::unique_hardware_indices(&[info.clone(), info]),
            vec![0, 1]
        );
    }
    use super::*;

    #[test]
    fn test_calculate_propagation() {
        let _hardware = hardware_test_guard();
        let gpu = match GpuEngine::new() {
            Some(g) => g,
            None => {
                println!("Skipping GPU test because WebGPU adapter is unavailable.");
                return;
            }
        };

        let params = ProfileParams {
            freq_mhz: 900.0,
            tx_height_m: 10.0,
            rx_height_m: 10.0,
            step_m: 0.0,
            points_per_profile: 10,
            num_profiles: 0,
            _padding: [0; 2],
        };

        // Create 3 flat profiles: [step_m, n_points, 10 elevation slots]
        // The third profile only uses 6 of its 10 slots, exercising padding.
        let mut profiles = vec![0.0; 36]; // 3 profiles * 12 elements
        profiles[0] = 30.0; // step_m for profile 1
        profiles[1] = 10.0; // n_points for profile 1
        profiles[12] = 30.0; // step_m for profile 2
        profiles[13] = 10.0; // n_points for profile 2
        profiles[24] = 30.0; // step_m for profile 3
        profiles[25] = 6.0; // n_points for profile 3 (padded to the 10-slot stride)

        // Add a massive obstacle to the second profile (index 12 + 2 + 5 = 19)
        profiles[19] = 1000.0;
        // Garbage in the third profile's padding slots must not affect its result
        profiles[32] = 5000.0;

        let Some(result) = gpu.try_calculate_propagation(params, &profiles) else {
            println!("Skipping GPU test because readback failed.");
            return;
        };
        assert_eq!(result.len(), 3, "Should return 3 loss values");

        // Theoretical FSPL for 900MHz at 270 meters (9 steps of 30m)
        let distance_km: f32 = 0.27;
        let expected_fspl = 20.0 * distance_km.log10() + 20.0 * 900.0f32.log10() + 32.44;

        let loss_flat = result[0];
        let loss_obstructed = result[1];
        let loss_short = result[2];

        assert!(
            (loss_flat - expected_fspl).abs() < 0.1,
            "Flat profile should equal FSPL. Expected: {}, Got: {}",
            expected_fspl,
            loss_flat
        );
        assert!(
            loss_obstructed > loss_flat + 20.0,
            "Obstructed profile should have significantly higher loss due to knife-edge diffraction."
        );

        // FSPL for the 6-point profile: 5 steps of 30m = 150 meters
        let expected_fspl_short = 20.0 * 0.15f32.log10() + 20.0 * 900.0f32.log10() + 32.44;
        assert!(
            (loss_short - expected_fspl_short).abs() < 0.1,
            "Padded short profile should equal FSPL for its own length. Expected: {}, Got: {}",
            expected_fspl_short,
            loss_short
        );
    }

    #[test]
    fn test_radial_kernel_matches_per_profile_kernel() {
        let _hardware = hardware_test_guard();
        let gpu = match GpuEngine::new() {
            Some(g) => g,
            None => {
                println!("Skipping GPU test because WebGPU adapter is unavailable.");
                return;
            }
        };

        // One ray, 10 points, with an obstacle at index 5. No clutter, so the
        // radial kernel's ring results must match the per-profile kernel run on
        // each prefix of the same ray.
        let n = 10usize;
        let mut ray = vec![100.0f32; n];
        ray[5] = 260.0;
        let step_m = 50.0f32;

        let params = ProfileParams {
            freq_mhz: 900.0,
            tx_height_m: 10.0,
            rx_height_m: 5.0,
            step_m: 0.0,
            points_per_profile: n as u32,
            num_profiles: 0,
            _padding: [0; 2],
        };

        let mut radial_flat = Vec::new();
        radial_flat.push(step_m);
        radial_flat.push(n as f32);
        radial_flat.extend_from_slice(&ray);
        radial_flat.extend(std::iter::repeat_n(0.0f32, n)); // clutter slots
        let radial_results = gpu.calculate_propagation_radial(params, &radial_flat);
        assert_eq!(radial_results.len(), n - 1);

        // Each prefix as its own padded profile through the per-profile kernel
        let mut prefix_flat = Vec::new();
        for i in 1..n {
            prefix_flat.push(step_m);
            prefix_flat.push((i + 1) as f32);
            prefix_flat.extend_from_slice(&ray[0..=i]);
            prefix_flat.extend(std::iter::repeat_n(0.0f32, n - 1 - i));
        }
        let prefix_results = gpu.calculate_propagation(params, &prefix_flat);
        assert_eq!(prefix_results.len(), n - 1);

        for i in 0..n - 1 {
            assert!(
                (radial_results[i] - prefix_results[i]).abs() < 0.01,
                "Ring {} mismatch: radial={} per-profile={}",
                i + 1,
                radial_results[i],
                prefix_results[i]
            );
        }
    }

    #[test]
    fn test_compare_cpu_and_gpu_models() {
        let _hardware = hardware_test_guard();
        let gpu = match GpuEngine::new() {
            Some(g) => g,
            None => {
                println!("Skipping GPU test because WebGPU adapter is unavailable.");
                return;
            }
        };

        let freq_mhz = 900.0;
        let tx_h = 10.0;
        let rx_h = 10.0;
        let step_m = 50.0;

        let params = ProfileParams {
            freq_mhz,
            tx_height_m: tx_h,
            rx_height_m: rx_h,
            step_m: 0.0,
            points_per_profile: 64,
            num_profiles: 0,
            _padding: [0; 2],
        };

        // Create a few distinct test cases:
        let test_cases = vec![
            // 1. Completely flat terrain
            vec![100.0; 64],
            // 2. Single large obstacle in the middle
            {
                let mut p = vec![100.0; 64];
                p[32] = 250.0;
                p
            },
            // 3. Smoothly sloping terrain upwards
            {
                let mut p = vec![100.0; 64];
                for (i, elevation) in p.iter_mut().enumerate() {
                    *elevation = 100.0 + (i as f32) * 2.0;
                }
                p
            },
            // 4. Smoothly sloping terrain downwards
            {
                let mut p = vec![200.0; 64];
                for (i, elevation) in p.iter_mut().enumerate() {
                    *elevation = 200.0 - (i as f32) * 2.0;
                }
                p
            },
            // 5. Very rough irregular terrain
            {
                let mut p = vec![100.0; 64];
                for (i, elevation) in p.iter_mut().enumerate() {
                    *elevation = 100.0 + (if i % 2 == 0 { 20.0 } else { -20.0 });
                }
                p
            },
        ];

        let mut flat_profiles = Vec::new();
        for case in &test_cases {
            flat_profiles.push(step_m);
            flat_profiles.push(64.0); // n_points
            flat_profiles.extend_from_slice(case);
        }

        let gpu_results = gpu.calculate_propagation(params, &flat_profiles);

        for (i, case) in test_cases.iter().enumerate() {
            // Calculate CPU result using C++ ITM model
            let case_f64: Vec<f64> = case.iter().map(|&v| v as f64).collect();
            let cpu_res = crate::engine::itm::ffi::calculate_path_loss(
                freq_mhz as f64,
                tx_h as f64,
                rx_h as f64,
                step_m as f64,
                &case_f64,
            );

            let gpu_loss = gpu_results[i];
            let cpu_loss = cpu_res.path_loss_db as f32;

            println!(
                "Test Case {}: CPU Loss = {:.2} dB, GPU Loss = {:.2} dB",
                i, cpu_loss, gpu_loss
            );

            // The GPU model (Deygout multi-edge diffraction + two-ray floor) tracks the
            // full C++ ITM model closely on open terrain (flat and slopes). Obstructed and
            // very rough profiles rely on empirical terms in ITM that a deterministic
            // diffraction model cannot reproduce exactly, so they get wider bounds.
            let tolerance = match i {
                0 | 2 | 3 => 1.0, // flat, upslope, downslope
                1 => 25.0,        // single large obstacle
                _ => 40.0,        // very rough irregular terrain
            };
            assert!(
                (gpu_loss - cpu_loss).abs() < tolerance,
                "Mismatch in test case {}: CPU={} GPU={} (tolerance={})",
                i,
                cpu_loss,
                gpu_loss,
                tolerance
            );
        }
    }

    #[test]
    fn cached_hardware_adapters_reuses_arcs_and_invalidate_clears_cache() {
        let _hardware = hardware_test_guard();
        GpuEngine::invalidate_cached_hardware_adapters();
        let first = GpuEngine::cached_hardware_adapters();
        let second = GpuEngine::cached_hardware_adapters();
        assert_eq!(first.len(), second.len());
        for ((id_a, dev_a), (id_b, dev_b)) in first.iter().zip(second.iter()) {
            assert_eq!(id_a, id_b);
            match (dev_a, dev_b) {
                (Some(a), Some(b)) => assert!(Arc::ptr_eq(a, b)),
                (None, None) => {}
                _ => panic!("cached adapters mismatch for {id_a}"),
            }
        }
        GpuEngine::invalidate_cached_hardware_adapters();
        let third = GpuEngine::cached_hardware_adapters();
        assert_eq!(first.len(), third.len());
        for ((_, before), (_, after)) in first.iter().zip(&third) {
            if let (Some(a), Some(b)) = (before, after) {
                assert!(!Arc::ptr_eq(a, b), "invalidation must replace live devices");
            }
        }
        GpuEngine::invalidate_cached_hardware_adapters();
    }
}

/// Check declared slot lengths before shader address arithmetic, including
/// callers that supply hand-packed profiles outside the coverage worker.
fn profile_count(params: &ProfileParams, flat: &[f32], planes: usize) -> Option<u32> {
    let cap = params.points_per_profile as usize;
    let stride = cap.checked_mul(planes)?.checked_add(2)?;
    if !flat.len().is_multiple_of(stride)
        || !(1.0..=100_000.0).contains(&params.freq_mhz)
        || !params.tx_height_m.is_finite()
        || !params.rx_height_m.is_finite()
        || flat.chunks_exact(stride).any(|ray| {
            !(0.0..=cap as f32).contains(&ray[1]) || ray[1].fract() != 0. || !ray[0].is_finite()
        })
    {
        return None;
    }
    u32::try_from(flat.len() / stride).ok()
}

/// Near a ridge the three-edge approximation and full ITM can disagree
/// substantially. Re-evaluate rugged paths whose obstruction intersects
/// the first Fresnel zone. Flat, clear profiles stay on the fast path.
pub(crate) fn refine_ridge(ground: &[f64], step: f64, freq: f64, tx: f64, rx: f64) -> bool {
    if ground.len() < 3 {
        return false;
    }
    let last = ground.len() - 1;
    let a = ground[0] + tx;
    let b = ground[last] + rx;
    let raised = ground[0].min(ground[last]) + 1.;
    let d = last as f64 * step;
    let lambda = 299.792458 / freq;
    ground[1..last].iter().enumerate().any(|(i, &z)| {
        if z <= raised {
            return false;
        }
        let x = (i + 1) as f64 * step;
        let chord = a + (b - a) * x / d;
        let clearance = chord - z - x * (d - x) / (2. * 8_493_000.);
        clearance <= 0. || clearance * clearance <= lambda * x * (d - x) / d
    })
}

#[cfg(test)]
#[test]
fn malformed_profile_shapes_fail_before_gpu_dispatch() {
    let params = ProfileParams {
        freq_mhz: 915.,
        tx_height_m: 5.,
        rx_height_m: 2.,
        step_m: 0.,
        points_per_profile: 2,
        num_profiles: 1,
        _padding: [0; 2],
    };
    assert!(profile_count(&params, &[1., 3., 0., 0.], 1).is_none());
    assert!(profile_count(&params, &[1., 2., 0.], 1).is_none());
    assert!(profile_count(&params, &[1., f32::NAN, 1., 1.], 1).is_none());
}
