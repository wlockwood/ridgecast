//! Exact knot lookup, without resampling a narrow sidelobe onto a coarser grid.
use super::GpuEngine;
use crate::graph::antenna_pattern::{MeasuredAntennaPattern, PatternSample};
use wgpu::util::DeviceExt;

pub(super) struct Pipeline {
    layout: wgpu::BindGroupLayout,
    #[cfg(test)]
    kernel: wgpu::ComputePipeline,
    preview: wgpu::ComputePipeline,
}

impl Pipeline {
    fn new(gpu: &GpuEngine) -> Self {
        let device = &gpu.device;
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Measured antenna cuts"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Antenna lookup layout"),
            bind_group_layouts: &[Some(&gpu.bind_group_layout), Some(&layout)],
            immediate_size: 0,
        });
        #[cfg(test)]
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Antenna lookup"),
            source: wgpu::ShaderSource::Wgsl(
                concat!(
                    include_str!("../shaders/knots.wgsl"),
                    "\n",
                    include_str!("../shaders/pattern.wgsl")
                )
                .into(),
            ),
        });
        #[cfg(test)]
        let kernel = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("Antenna lookup"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("main"),
            cache: None,
            compilation_options: Default::default(),
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Radial propagation with measured cuts and clutter"),
            source: wgpu::ShaderSource::Wgsl(
                concat!(
                    include_str!("../shaders/propagation.wgsl"),
                    "\n",
                    include_str!("../shaders/knots.wgsl"),
                    "\n",
                    include_str!("../shaders/preview.wgsl")
                )
                .into(),
            ),
        });
        let preview = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("Fused radial preview"),
            layout: Some(&pipeline_layout),
            module: &shader,
            entry_point: Some("preview_main"),
            cache: None,
            compilation_options: Default::default(),
        });
        Self {
            layout,
            #[cfg(test)]
            kernel,
            preview,
        }
    }
}

fn rows(patterns: [Option<&MeasuredAntennaPattern>; 2]) -> [&[PatternSample]; 4] {
    std::array::from_fn(|row| match patterns[row / 2] {
        Some(cut) if row % 2 == 0 => cut.azimuth.as_slice(),
        Some(cut) => cut.elevation.as_slice(),
        None => &[],
    })
}

impl GpuEngine {
    fn pattern_group(
        &self,
        patterns: [Option<&MeasuredAntennaPattern>; 2],
    ) -> Option<(wgpu::BindGroup, [u32; 8])> {
        if patterns.iter().flatten().any(|p| p.validate().is_err()) {
            return None;
        }
        let rows = rows(patterns);
        let width = rows.iter().map(|r| r.len()).max()?.max(1);
        if width == 0 || width > self.device.limits().max_texture_dimension_2d as usize {
            return None;
        }
        let mut texels = vec![[0f32; 2]; 4 * width];
        let mut params = [0u32; 8];

        for (row, samples) in rows.iter().enumerate() {
            params[row] = samples.len() as u32;
            // f32 angle rounding at 360 degrees is about 0.00003 degrees.
            // Keep very steep or coincident knots on the double-precision path.
            if samples
                .windows(2)
                .any(|pair| too_steep(&pair[0], &pair[1], 0.))
                || (row % 2 == 0
                    && !samples.is_empty()
                    && too_steep(samples.last()?, samples.first()?, 360.))
            {
                return None;
            }
            for (index, point) in samples.iter().enumerate() {
                texels[row * width + index] =
                    [point.angle_deg as f32, point.relative_gain_db as f32];
            }
        }
        let pipeline = self.pattern_pipeline.get_or_init(|| Pipeline::new(self));
        let texture = self.device.create_texture_with_data(
            &self.queue,
            &wgpu::TextureDescriptor {
                label: Some("Azimuth and elevation gain knots"),
                size: wgpu::Extent3d {
                    width: width as u32,
                    height: 4,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rg32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::util::TextureDataOrder::LayerMajor,
            bytemuck::cast_slice(&texels),
        );
        let view = texture.create_view(&Default::default());
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Measured antenna cuts"),
            layout: &pipeline.layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            }],
        });
        Some((group, params))
    }

    /// Return separate loss and gain planes. This avoids an intermediate
    /// readback and keeps access to the physical path loss for diagnostics.
    pub(crate) fn preview(
        &self,
        mut params: super::ProfileParams,
        flat: &[f32],
        surface: &[f32],
        patterns: [Option<&MeasuredAntennaPattern>; 2],
        queries: &[[f32; 4]],
    ) -> Option<(Vec<f32>, Vec<f32>)> {
        let cap = params.points_per_profile as usize;
        if !(2..=16384).contains(&cap) || flat.is_empty() || !flat.len().is_multiple_of(2 * cap + 2)
        {
            return None;
        }
        let rays = super::profile_count(&params, flat, 2)? as usize;
        let count = rays.checked_mul(cap - 1)?;
        if count > 256 * 1024
            || (!surface.is_empty() && surface.len() != 2 * cap * rays)
            || queries.len() != count
        {
            return None;
        }
        params._padding[0] = u32::from(!surface.is_empty());
        let (group, counts) = self.pattern_group(patterns)?;
        let mut packed = Vec::with_capacity(flat.len() + 4 + surface.len() + count * 4);
        packed.extend_from_slice(flat);
        packed.extend(counts[..4].iter().map(|&n| n as f32));
        packed.extend_from_slice(surface);
        packed.extend_from_slice(bytemuck::cast_slice(queries));
        params.num_profiles = rays as u32;
        let pipeline = self.pattern_pipeline.get()?;
        let mut losses = self.dispatch(
            &pipeline.preview,
            params,
            &packed,
            (count * 2) as u32,
            Some(&group),
        )?;
        if losses.len() != count * 2 || !losses.iter().all(|x| x.is_finite()) {
            return None;
        }
        let gains = losses.split_off(count);
        Some((losses, gains))
    }

    #[cfg(test)]
    /// Each query contains local azimuth and elevation at both ends. An absent
    /// horizontal cut carries the analytic dB correction in its azimuth slot.
    /// Missing vertical cuts contribute zero (analytic vertical uses the CPU).
    pub(crate) fn pattern_offsets(
        &self,
        patterns: [Option<&MeasuredAntennaPattern>; 2],
        queries: &[[f32; 4]],
    ) -> Option<Vec<f32>> {
        if queries.is_empty() {
            return Some(Vec::new());
        }
        if queries.len() > 256 * 1024 || patterns.iter().flatten().any(|p| p.validate().is_err()) {
            return None;
        }
        let (group, mut params) = self.pattern_group(patterns)?;
        let pipeline = self.pattern_pipeline.get()?;
        params[4] = queries.len() as u32;
        self.dispatch(
            &pipeline.kernel,
            params,
            bytemuck::cast_slice(queries),
            params[4],
            Some(&group),
        )
        .filter(|gains| gains.len() == queries.len() && gains.iter().all(|v| v.is_finite()))
    }
}

fn too_steep(a: &PatternSample, b: &PatternSample, wrap: f64) -> bool {
    let span = b.angle_deg + wrap - a.angle_deg;
    span < 0.0001 || (a.relative_gain_db - b.relative_gain_db).abs() > 100. * span
}
