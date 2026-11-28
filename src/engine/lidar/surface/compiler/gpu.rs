//! Transactional GPU numeric finishing and exact CPU support replay.

use crate::engine::gpu::ComputeDevice;
use crate::engine::lidar::geometry::{CellSupport, SupportAccumulator};
use crate::engine::lidar::surface::{
    MAX_DTM_GAP_SPAN_M, NODATA, SurfacePair, memory, try_clone_slice, try_filled_vec,
};
use crate::engine::lidar::{SurfaceError, SurfaceErrorCode};
use rayon::prelude::*;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Largest total device allocation (bytes) one crop may need before falling back to the CPU.
const DEVICE_BUDGET: u64 = 256 * 1024 * 1024;
/// Invocations per workgroup; must match `@workgroup_size` in `lidar_surface.wgsl`.
const WORKGROUP: u32 = 128;
// Four compensated focal passes and bounded interpolation must fit 1mm,
// including inherited rounding. Wider envelopes require qualification.
const MAX_ABS_ELEVATION: f32 = 1024.0;

/// Why GPU finishing did not produce a result. Everything except `Canceled` means the caller
/// retries the crop on the CPU; `Device` additionally poisons the compiler for later crops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SurfaceGpuFailure {
    Unavailable,
    Limits,
    Precision,
    Device,
    Canceled,
}

impl SurfaceGpuFailure {
    pub(crate) fn is_canceled(self) -> bool {
        self == Self::Canceled
    }
    pub(crate) fn surface_error(self) -> SurfaceError {
        match self {
            Self::Canceled => SurfaceError::canceled(),
            Self::Limits => SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                "GPU surface compiler exceeds memory or device limits",
            ),
            Self::Precision => SurfaceError::new(
                SurfaceErrorCode::SurfaceIncomplete,
                "surface exceeds the qualified GPU precision envelope",
            ),
            Self::Unavailable | Self::Device => SurfaceError::new(
                SurfaceErrorCode::SurfaceIncomplete,
                "GPU surface compiler unavailable; CPU retry required",
            ),
        }
    }
}

/// `Err(Canceled)` when the caller canceled or the owning download task is no longer current.
fn active(cancel: &AtomicBool) -> Result<(), SurfaceGpuFailure> {
    if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active() {
        Err(SurfaceGpuFailure::Canceled)
    } else {
        Ok(())
    }
}

fn allocation_error(error: SurfaceError) -> SurfaceGpuFailure {
    if error.code == SurfaceErrorCode::Canceled {
        SurfaceGpuFailure::Canceled
    } else {
        SurfaceGpuFailure::Limits
    }
}

/// Checks the pair is well-formed, fits the device limits and the GPU precision envelope, and
/// reserves host memory. Returns the device bytes the crop needs (four planes plus the uniform).
fn validate_pair(pair: &SurfacePair, limits: &wgpu::Limits) -> Result<u64, SurfaceGpuFailure> {
    let raster = &pair.dsm;
    let count = raster
        .width
        .checked_mul(raster.height)
        .ok_or(SurfaceGpuFailure::Limits)?;
    if count == 0
        || count > u32::MAX as usize
        || raster.width > i32::MAX as usize
        || raster.height > i32::MAX as usize
        || pair.dtm.width != raster.width
        || pair.dtm.height != raster.height
        || pair.dtm.resolution_m != raster.resolution_m
        || pair.dtm.min_x != raster.min_x
        || pair.dtm.max_y != raster.max_y
        || raster.data.len() != count
        || pair.dtm.data.len() != count
        || pair.support.cells.len() != count
        || !raster.resolution_m.is_finite()
        || raster.resolution_m <= 0.0
        || limits.max_storage_buffers_per_shader_stage < 3
        || limits.max_compute_invocations_per_workgroup < WORKGROUP
        || limits.max_compute_workgroup_size_x < WORKGROUP
        || limits.max_compute_workgroups_per_dimension == 0
    {
        return Err(SurfaceGpuFailure::Limits);
    }
    let bytes = count as u64 * 8;
    let total = bytes * 4 + 16;
    let groups = (count as u64).div_ceil(u64::from(WORKGROUP));
    let max_groups = u64::from(limits.max_compute_workgroups_per_dimension);
    if total > DEVICE_BUDGET
        || bytes > limits.max_buffer_size
        || bytes > limits.max_storage_buffer_binding_size
        || groups > max_groups * max_groups
    {
        return Err(SurfaceGpuFailure::Limits);
    }
    // Original pair, immutable upload, transactional output, support snapshots.
    // Enclosing execution also reserves these against other retained crops.
    memory::admit_bytes(count as u64 * 80).map_err(allocation_error)?;
    if raster
        .data
        .iter()
        .chain(&pair.dtm.data)
        .any(|z| *z != NODATA && (!z.is_finite() || z.abs() > MAX_ABS_ELEVATION))
    {
        return Err(SurfaceGpuFailure::Precision);
    }
    Ok(total)
}

struct Buffers {
    capacity: u64,
    params: wgpu::Buffer,
    a: wgpu::Buffer,
    b: wgpu::Buffer,
    // Bind groups retain directional scratch; retain the owner explicitly too.
    _estimates: wgpu::Buffer,
    staging: wgpu::Buffer,
    ab: wgpu::BindGroup,
    ba: wgpu::BindGroup,
}

pub(crate) struct GpuSurfaceCompiler {
    compute: ComputeDevice,
    layout: wgpu::BindGroupLayout,
    pipelines: Vec<wgpu::ComputePipeline>,
    buffers: Option<Buffers>,
    failed: bool,
    pending: Option<wgpu::SubmissionIndex>,
}

impl GpuSurfaceCompiler {
    pub(crate) fn new(compute: ComputeDevice) -> Result<Self, SurfaceGpuFailure> {
        if compute.identity.is_empty()
            || compute.limits.max_storage_buffers_per_shader_stage < 3
            || compute.limits.max_compute_invocations_per_workgroup < WORKGROUP
        {
            return Err(SurfaceGpuFailure::Unavailable);
        }
        let validation = compute
            .device
            .push_error_scope(wgpu::ErrorFilter::Validation);
        let internal = compute.device.push_error_scope(wgpu::ErrorFilter::Internal);
        let oom = compute
            .device
            .push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let shader = compute
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("LiDAR surface finishing"),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!(
                    "../../../shaders/lidar_surface.wgsl"
                ))),
            });
        let entries: Vec<_> = (0..4)
            .map(|binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: if binding == 0 {
                        wgpu::BufferBindingType::Uniform
                    } else {
                        wgpu::BufferBindingType::Storage {
                            read_only: binding == 1,
                        }
                    },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            })
            .collect();
        let layout = compute
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("LiDAR finishing layout"),
                entries: &entries,
            });
        let pipeline_layout =
            compute
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("LiDAR finishing pipeline layout"),
                    bind_group_layouts: &[Some(&layout)],
                    immediate_size: 0,
                });
        let pipelines = [
            "fill_surface",
            "fill_ground",
            "bracket_rows",
            "bracket_columns",
            "finish",
        ]
        .into_iter()
        .map(|entry| {
            compute
                .device
                .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(entry),
                    layout: Some(&pipeline_layout),
                    module: &shader,
                    entry_point: Some(entry),
                    cache: None,
                    compilation_options: Default::default(),
                })
        })
        .collect();
        let has_oom = pollster::block_on(oom.pop()).is_some();
        let has_internal = pollster::block_on(internal.pop()).is_some();
        let has_validation = pollster::block_on(validation.pop()).is_some();
        if has_oom || has_internal || has_validation {
            return Err(SurfaceGpuFailure::Device);
        }
        Ok(Self {
            compute,
            layout,
            pipelines,
            buffers: None,
            failed: false,
            pending: None,
        })
    }

    /// Returns `(host_bytes, device_bytes)` a crop of this size needs, for admission before
    /// `finish`. The device figure matches `validate_pair`; the host figure is 80 bytes per cell.
    pub(crate) fn required_bytes(pair: &SurfacePair) -> Result<(u64, u64), SurfaceGpuFailure> {
        let count = pair
            .dsm
            .width
            .checked_mul(pair.dsm.height)
            .ok_or(SurfaceGpuFailure::Limits)? as u64;
        Ok((
            count.checked_mul(80).ok_or(SurfaceGpuFailure::Limits)?,
            count
                .checked_mul(32)
                .and_then(|n| n.checked_add(16))
                .ok_or(SurfaceGpuFailure::Limits)?,
        ))
    }

    /// Cached resources remain live between crops and must stay reserved by
    /// the singleton execution context, including after a canceled submission.
    pub(crate) fn retained_device_bytes(&self) -> u64 {
        self.buffers
            .as_ref()
            .map_or(0, |buffers| buffers.capacity * 4 + 16)
    }

    /// Background-worker cleanup. Drain an interrupted submission before
    /// releasing admission or allowing another allocation to grow the cache.
    pub(crate) fn release_buffers(&mut self) {
        if self.drain_previous(None).is_err() {
            self.failed = true;
        }
        self.buffers = None;
        self.pending = None;
    }

    /// Waits (up to 30 s) for the last submission to finish so its buffers can be reused or
    /// freed. With `cancel`, returns `Canceled` promptly; a timeout is reported as `Device`.
    fn drain_previous(&mut self, cancel: Option<&AtomicBool>) -> Result<(), SurfaceGpuFailure> {
        let Some(submission) = self.pending.clone() else {
            return Ok(());
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(cancel) = cancel {
                active(cancel)?;
            }
            match self.compute.device.poll(wgpu::PollType::Wait {
                submission_index: Some(submission.clone()),
                timeout: Some(Duration::from_millis(20)),
            }) {
                Ok(_) => {
                    self.pending = None;
                    return Ok(());
                }
                Err(wgpu::PollError::Timeout) if Instant::now() < deadline => {}
                Err(_) => return Err(SurfaceGpuFailure::Device),
            }
        }
    }

    fn prepare_buffers(&mut self, bytes: u64) {
        if self
            .buffers
            .as_ref()
            .is_some_and(|buffers| buffers.capacity >= bytes)
        {
            return;
        }
        // Never hold old and new device capacity during growth.
        self.buffers = None;
        let create = |size, usage| {
            self.compute.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("LiDAR finishing buffer"),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let params = create(
            16,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let usage = wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_SRC
            | wgpu::BufferUsages::COPY_DST;
        let a = create(bytes, usage);
        let b = create(bytes, usage);
        let estimates = create(bytes, wgpu::BufferUsages::STORAGE);
        let staging = create(
            bytes,
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        let group = |source: &wgpu::Buffer, destination: &wgpu::Buffer| {
            let entries: Vec<_> = [&params, source, destination, &estimates]
                .into_iter()
                .enumerate()
                .map(|(binding, buffer)| wgpu::BindGroupEntry {
                    binding: binding as u32,
                    resource: buffer.as_entire_binding(),
                })
                .collect();
            self.compute
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("LiDAR finishing bindings"),
                    layout: &self.layout,
                    entries: &entries,
                })
        };
        let ab = group(&a, &b);
        let ba = group(&b, &a);
        self.buffers = Some(Buffers {
            capacity: bytes,
            params,
            a,
            b,
            _estimates: estimates,
            staging,
            ab,
            ba,
        });
    }

    /// Input planes and evidence change only after complete successful readback.
    ///
    /// Blocks on the device, so it runs on a background worker only. On `Err`, `pair` is
    /// untouched and the caller retries on the CPU (unless the failure is `Canceled`).
    pub(crate) fn finish(
        &mut self,
        pair: &mut SurfacePair,
        cancel: &AtomicBool,
    ) -> Result<(), SurfaceGpuFailure> {
        active(cancel)?;
        if self.failed {
            return Err(SurfaceGpuFailure::Device);
        }
        self.drain_previous(Some(cancel))?;
        validate_pair(pair, &self.compute.limits)?;
        let result = self.finish_inner(pair, cancel);
        if let Err(failure) = result {
            if self.pending.is_none() || failure == SurfaceGpuFailure::Device {
                self.buffers = None;
            }
            if failure == SurfaceGpuFailure::Device {
                self.failed = true;
                self.pending = None;
            }
        }
        result
    }
}

impl GpuSurfaceCompiler {
    fn finish_inner(
        &mut self,
        pair: &mut SurfacePair,
        cancel: &AtomicBool,
    ) -> Result<(), SurfaceGpuFailure> {
        let width = pair.dsm.width;
        let height = pair.dsm.height;
        let count = width * height;
        let bytes = count as u64 * 8;
        let groups = (count as u32).div_ceil(WORKGROUP);
        let groups_x = groups.min(self.compute.limits.max_compute_workgroups_per_dimension);
        let span = (MAX_DTM_GAP_SPAN_M / pair.dtm.resolution_m)
            .ceil()
            .max(1.0)
            .min(width.max(height) as f64) as usize;
        let upload_span = super::span(super::BuildStage::Upload, bytes, count as u64);
        let mut upload = try_filled_vec(count, [NODATA; 2]).map_err(allocation_error)?;
        for (i, cell) in upload.iter_mut().enumerate() {
            if i % 4096 == 0 {
                active(cancel)?;
            }
            *cell = [pair.dsm.data[i], pair.dtm.data[i]];
        }
        let validation = self
            .compute
            .device
            .push_error_scope(wgpu::ErrorFilter::Validation);
        let internal = self
            .compute
            .device
            .push_error_scope(wgpu::ErrorFilter::Internal);
        let oom = self
            .compute
            .device
            .push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        self.prepare_buffers(bytes);
        let buffers = self.buffers.as_ref().ok_or(SurfaceGpuFailure::Device)?;
        let params = [
            width as u32,
            height as u32,
            span as u32,
            groups_x * WORKGROUP,
        ];
        self.compute
            .queue
            .write_buffer(&buffers.params, 0, bytemuck::cast_slice(&params));
        self.compute
            .queue
            .write_buffer(&buffers.a, 0, bytemuck::cast_slice(&upload));
        drop(upload);
        drop(upload_span);
        let dispatch_span = super::span(super::BuildStage::DispatchReadback, bytes, count as u64);
        let mut encoder =
            self.compute
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("LiDAR finishing"),
                });
        for (pipeline, group, work) in [
            (0, &buffers.ab, count),
            (1, &buffers.ba, count),
            (1, &buffers.ab, count),
            (1, &buffers.ba, count),
            (2, &buffers.ab, height),
            (3, &buffers.ab, width),
            (4, &buffers.ab, count),
        ] {
            active(cancel)?;
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("LiDAR finishing stage"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipelines[pipeline]);
            pass.set_bind_group(0, group, &[]);
            let n = (work as u32).div_ceil(WORKGROUP);
            // Short row/column passes share the uniform's dispatch stride.
            pass.dispatch_workgroups(n.min(groups_x), n.div_ceil(groups_x), 1);
        }
        encoder.copy_buffer_to_buffer(&buffers.b, 0, &buffers.staging, 0, bytes);
        self.pending = Some(self.compute.queue.submit(Some(encoder.finish())));
        let slice = buffers.staging.slice(..bytes);
        let (sender, receiver) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        // Cancel pending mapping and release host view on every error path.
        struct Unmap<'a>(&'a wgpu::Buffer);
        impl Drop for Unmap<'_> {
            fn drop(&mut self) {
                self.0.unmap();
            }
        }
        let _unmap = Unmap(&buffers.staging);
        let deadline = Instant::now() + Duration::from_secs(30);
        // No extra CPU pool/thread: honor the installed execution worker budget.
        let replay = {
            let _support_span = super::span(super::BuildStage::Support, 0, count as u64);
            replay_support(pair, span, cancel)?
        };
        loop {
            active(cancel)?;
            match receiver.try_recv() {
                Ok(Ok(())) => break,
                Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err(SurfaceGpuFailure::Device);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            if Instant::now() >= deadline {
                return Err(SurfaceGpuFailure::Device);
            }
            match self.compute.device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_millis(20)),
            }) {
                Ok(_) | Err(wgpu::PollError::Timeout) => {}
                Err(_) => return Err(SurfaceGpuFailure::Device),
            }
        }
        let has_oom = pollster::block_on(oom.pop()).is_some();
        let has_internal = pollster::block_on(internal.pop()).is_some();
        let has_validation = pollster::block_on(validation.pop()).is_some();
        if has_oom || has_internal || has_validation {
            return Err(SurfaceGpuFailure::Device);
        }
        self.pending = None;
        let mapped = slice
            .get_mapped_range()
            .map_err(|_| SurfaceGpuFailure::Device)?;
        let cells = bytemuck::try_cast_slice::<u8, [f32; 2]>(&mapped)
            .map_err(|_| SurfaceGpuFailure::Device)?;
        if cells.len() != count {
            return Err(SurfaceGpuFailure::Device);
        }
        let mut dsm = try_filled_vec(count, NODATA).map_err(allocation_error)?;
        let mut dtm = try_filled_vec(count, NODATA).map_err(allocation_error)?;
        for (i, cell) in cells.iter().enumerate() {
            if i % 4096 == 0 {
                active(cancel)?;
            }
            if cell
                .iter()
                .any(|z| *z != NODATA && (!z.is_finite() || z.abs() > MAX_ABS_ELEVATION + 0.001))
                || (cell[0] != NODATA) != (replay.masks[i] & 1 != 0)
                || (cell[1] != NODATA) != (replay.masks[i] & 2 != 0)
            {
                return Err(SurfaceGpuFailure::Precision);
            }
            for (actual, reference) in [(cell[0], replay.top[i]), (cell[1], replay.ground[i])] {
                if actual != NODATA && (actual - reference).abs() > 0.001 {
                    return Err(SurfaceGpuFailure::Precision);
                }
            }
            let repaired = preserve_quantized_obstruction(*cell, [replay.top[i], replay.ground[i]]);
            dsm[i] = repaired[0];
            dtm[i] = repaired[1];
        }
        drop(mapped);
        drop(dispatch_span);
        active(cancel)?;
        pair.dsm.data = dsm;
        pair.dtm.data = dtm;
        pair.support.cells = replay.support;
        Ok(())
    }
}

struct Replay {
    support: Vec<CellSupport>,
    masks: Vec<u8>,
    top: Vec<f32>,
    ground: Vec<f32>,
}

/// Returns the GPU cell pair, or the CPU reference pair when the two disagree on the quantized
/// obstruction bin (DSM minus DTM).
fn preserve_quantized_obstruction(gpu: [f32; 2], cpu: [f32; 2]) -> [f32; 2] {
    let quantize = crate::engine::lidar::geometry::quantize_obstruction;
    // A sub-mm float difference must never shift the stored obstruction by
    // one full 0.6m bin. GPU/CPU masks and numeric envelope were checked first.
    if gpu[0] != NODATA
        && gpu[1] != NODATA
        && quantize(f64::from((gpu[0] - gpu[1]).max(0.0)))
            != quantize(f64::from((cpu[0] - cpu[1]).max(0.0)))
    {
        cpu
    } else {
        gpu
    }
}

/// CPU reference for the GPU fill/bracket stages, mirroring the shader's pass order. Produces
/// the exact presence masks (bit 1 = DSM, bit 2 = DTM), reference elevations used to verify the
/// GPU readback, and the support evidence, which only the CPU computes. `span` is the maximum
/// DTM gap, in cells, that interpolation may bridge.
fn replay_support(
    pair: &SurfacePair,
    span: usize,
    cancel: &AtomicBool,
) -> Result<Replay, SurfaceGpuFailure> {
    let width = pair.dsm.width;
    let height = pair.dsm.height;
    let count = width * height;
    let resolution = pair.dsm.resolution_m;
    let mut masks = try_filled_vec(count, 0_u8).map_err(allocation_error)?;
    for (i, mask) in masks.iter_mut().enumerate() {
        if i % 4096 == 0 {
            active(cancel)?;
        }
        *mask = u8::from(pair.dsm.data[i] != NODATA) | (u8::from(pair.dtm.data[i] != NODATA) << 1);
    }
    let mut support = try_clone_slice(&pair.support.cells).map_err(allocation_error)?;
    let mut top = try_clone_slice(&pair.dsm.data).map_err(allocation_error)?;
    let mut ground = try_clone_slice(&pair.dtm.data).map_err(allocation_error)?;
    for (bit, radius) in [(1_u8, 2_usize), (2, 4), (2, 4), (2, 4)] {
        active(cancel)?;
        let before = try_clone_slice(&masks).map_err(allocation_error)?;
        let evidence = try_clone_slice(&support).map_err(allocation_error)?;
        let plane = if bit == 1 { &mut top } else { &mut ground };
        let elevations = try_clone_slice(plane).map_err(allocation_error)?;
        masks
            .par_chunks_mut(width)
            .zip(support.par_chunks_mut(width))
            .zip(plane.par_chunks_mut(width))
            .enumerate()
            .for_each(|(row, ((mask_row, evidence_row), output_row))| {
                for (col, (mask, target)) in mask_row.iter_mut().zip(evidence_row).enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    if *mask & bit != 0 {
                        continue;
                    }
                    let mut donors = SupportAccumulator::default();
                    let mut present = false;
                    let mut sum = 0.0_f64;
                    let mut samples = 0_usize;
                    for r in row.saturating_sub(radius)..=(row + radius).min(height - 1) {
                        for c in col.saturating_sub(radius)..=(col + radius).min(width - 1) {
                            let i = r * width + c;
                            if before[i] & bit != 0 {
                                present = true;
                                sum += f64::from(elevations[i]);
                                samples += 1;
                                donors.include(
                                    evidence[i],
                                    bit == 2,
                                    (c as f64 - col as f64).hypot(r as f64 - row as f64)
                                        * resolution,
                                );
                            }
                        }
                    }
                    if present {
                        *mask |= bit;
                        donors.apply(target, bit == 2, false);
                        output_row[col] = (sum / samples as f64) as f32;
                    }
                }
            });
    }
    active(cancel)?;
    let mut donors =
        try_filled_vec(count, SupportAccumulator::default()).map_err(allocation_error)?;
    let mut inferred = try_filled_vec(count, 0_u8).map_err(allocation_error)?;
    let mut sums = try_filled_vec(count, 0.0_f64).map_err(allocation_error)?;
    // Row before column, with no intermediate mutation of the ground mask.
    for (lines, length, stride, start_stride) in
        [(height, width, 1, width), (width, height, width, 1)]
    {
        for line in 0..lines {
            active(cancel)?;
            let start = line * start_stride;
            let mut pos = 0;
            while pos < length {
                if masks[start + pos * stride] & 2 != 0 {
                    pos += 1;
                    continue;
                }
                let gap = pos;
                while pos < length && masks[start + pos * stride] & 2 == 0 {
                    pos += 1;
                }
                if gap == 0 || pos == length || pos - (gap - 1) > span + 1 {
                    continue;
                }
                let before = gap - 1;
                for target in gap..pos {
                    let i = start + target * stride;
                    donors[i].include(
                        support[start + before * stride],
                        true,
                        (target - before) as f64 * resolution,
                    );
                    donors[i].include(
                        support[start + pos * stride],
                        true,
                        (pos - target) as f64 * resolution,
                    );
                    let a = f64::from(ground[start + before * stride]);
                    let b = f64::from(ground[start + pos * stride]);
                    sums[i] += a + (b - a) * ((target - before) as f64 / (pos - before) as f64);
                    inferred[i] += 1;
                }
            }
        }
    }
    for (i, donor) in donors.into_iter().enumerate() {
        if i % 4096 == 0 {
            active(cancel)?;
        }
        if inferred[i] != 0 {
            donor.apply(&mut support[i], true, true);
            masks[i] |= 2;
            ground[i] = (sums[i] / f64::from(inferred[i])) as f32;
        }
    }
    Ok(Replay {
        support,
        masks,
        top,
        ground,
    })
}

#[cfg(test)]
#[path = "gpu_tests.rs"]
mod tests;
