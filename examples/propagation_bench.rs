//! Benchmark comparing Full ITM (CPU), "Almost-ITM" GPU kernel, and Straight Line-of-Sight.
//!
//! Run with:
//!     cargo run --release --example propagation_bench

use rayon::prelude::*;
use ridgecast::engine::gpu::{GpuEngine, ProfileParams};
use ridgecast::engine::itm::ffi::calculate_path_loss;
use std::borrow::Cow;
use std::time::Instant;

/// Effective Earth radius in metres (the usual 4/3 refraction factor on the mean radius), used
/// for the earth-bulge term in the line-of-sight models. The WGSL copy below must match.
const EARTH_RADIUS_EFF: f64 = 8_493_000.0;

// ============================================================================
// Straight Line-of-Sight Implementations (CPU)
// ============================================================================

/// Free Space Path Loss (FSPL) in dB according to ITU-R P.525-2.
#[inline(always)]
fn fspl_db(distance_m: f64, freq_mhz: f64) -> f64 {
    let d_km = (distance_m / 1000.0).max(0.001);
    20.0 * d_km.log10() + 20.0 * freq_mhz.log10() + 32.44
}

/// Straight Line-of-Sight check with early termination on first obstruction.
/// Returns true if clear, false if obstructed.
#[allow(clippy::needless_range_loop)]
#[inline(always)]
fn los_check_early_exit(tx_height_m: f64, rx_height_m: f64, step_m: f64, profile: &[f64]) -> bool {
    let n = profile.len();
    if n < 2 {
        return true;
    }
    let total_d = step_m * (n - 1) as f64;
    let tx_asl = profile[0] + tx_height_m;
    let rx_asl = profile[n - 1] + rx_height_m;

    for i in 1..n - 1 {
        let d1 = step_m * i as f64;
        let d2 = total_d - d1;
        let chord = tx_asl + (rx_asl - tx_asl) * (d1 / total_d);
        let bulge = (d1 * d2) / (2.0 * EARTH_RADIUS_EFF);
        let ground = profile[i];
        if ground + bulge > chord {
            return false;
        }
    }
    true
}

/// Straight Line-of-Sight scan: checks all points, computing minimum clearance.
/// Returns minimum clearance in meters (> 0 means clear, < 0 means obstructed).
#[allow(clippy::needless_range_loop)]
#[inline(always)]
fn los_min_clearance(tx_height_m: f64, rx_height_m: f64, step_m: f64, profile: &[f64]) -> f64 {
    let n = profile.len();
    if n < 2 {
        return 0.0;
    }
    let total_d = step_m * (n - 1) as f64;
    let tx_asl = profile[0] + tx_height_m;
    let rx_asl = profile[n - 1] + rx_height_m;

    let mut min_clearance = f64::INFINITY;
    for i in 1..n - 1 {
        let d1 = step_m * i as f64;
        let d2 = total_d - d1;
        let chord = tx_asl + (rx_asl - tx_asl) * (d1 / total_d);
        let bulge = (d1 * d2) / (2.0 * EARTH_RADIUS_EFF);
        let clearance = chord - (profile[i] + bulge);
        if clearance < min_clearance {
            min_clearance = clearance;
        }
    }
    min_clearance
}

/// Straight Line-of-Sight Path Loss:
/// If clear: FSPL
/// If obstructed: FSPL + a flat 100 dB obstacle penalty (a stand-in, not a diffraction model)
#[inline(always)]
fn los_path_loss(
    freq_mhz: f64,
    tx_height_m: f64,
    rx_height_m: f64,
    step_m: f64,
    profile: &[f64],
) -> f64 {
    let total_d = step_m * (profile.len().saturating_sub(1)) as f64;
    let base_fspl = fspl_db(total_d, freq_mhz);
    if los_check_early_exit(tx_height_m, rx_height_m, step_m, profile) {
        base_fspl
    } else {
        base_fspl + 100.0
    }
}

// ============================================================================
// Straight Line-of-Sight GPU Pipeline
// ============================================================================

/// Minimal compute kernel: one invocation per profile, same packed layout as the production
/// kernel ([step_m, point_count, elevations...] per profile). Writes 0.0 for degenerate profiles.
const LOS_WGSL: &str = r#"
struct ProfileParams {
    freq_mhz: f32,
    tx_height_m: f32,
    rx_height_m: f32,
    step_m: f32,
    points_per_profile: u32,
    num_profiles: u32,
}

@group(0) @binding(0) var<uniform> params: ProfileParams;
@group(0) @binding(1) var<storage, read> profiles: array<f32>;
@group(0) @binding(2) var<storage, read_write> results: array<f32>;

const EARTH_RADIUS_EFF: f32 = 8493000.0;

fn log10(x: f32) -> f32 {
    return log2(x) * 0.3010299956639812;
}

fn fspl(distance_m: f32, freq_mhz: f32) -> f32 {
    let d_km = max(distance_m / 1000.0, 0.001);
    return 20.0 * log10(d_km) + 20.0 * log10(freq_mhz) + 32.44;
}

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let profile_idx = global_id.x;
    if (profile_idx >= params.num_profiles) {
        return;
    }

    let stride = params.points_per_profile + 2u;
    let start_idx = profile_idx * stride;
    let step_m = profiles[start_idx];
    let n_points = u32(profiles[start_idx + 1u]);
    let base = start_idx + 2u;

    if (n_points < 2u || step_m <= 0.0) {
        results[profile_idx] = 0.0;
        return;
    }

    let last = n_points - 1u;
    let d_total = f32(last) * step_m;
    let tx_asl = profiles[base] + params.tx_height_m;
    let rx_asl = profiles[base + last] + params.rx_height_m;

    var obstructed = 0.0;
    for (var i = 1u; i < last; i = i + 1u) {
        let d1 = f32(i) * step_m;
        let d2 = d_total - d1;
        let bulge = (d1 * d2) / (2.0 * EARTH_RADIUS_EFF);
        let chord = tx_asl + (rx_asl - tx_asl) * (d1 / d_total);
        if (profiles[base + i] + bulge > chord) {
            obstructed = 100.0;
            break;
        }
    }

    results[profile_idx] = fspl(d_total, params.freq_mhz) + obstructed;
}
"#;

/// Standalone wgpu pipeline for the line-of-sight kernel, so it can be timed against the
/// production `GpuEngine` on the same adapter.
struct GpuLosEngine {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    bind_group_layout: wgpu::BindGroupLayout,
}

impl GpuLosEngine {
    fn new(adapter: &wgpu::Adapter) -> Option<Self> {
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("LOS Shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(LOS_WGSL)),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("LOS Bind Group Layout"),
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
            label: Some("LOS Pipeline Layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("LOS Pipeline"),
            layout: Some(&pipeline_layout),
            module: &shader,
            entry_point: Some("main"),
            cache: None,
            compilation_options: Default::default(),
        });

        Some(Self {
            device,
            queue,
            pipeline,
            bind_group_layout,
        })
    }

    /// Runs the LOS kernel over packed profiles and blocks for the readback. Returns an empty
    /// vector if there are no profiles or the buffer map fails. `params.step_m` is ignored; the
    /// step travels with each profile.
    fn calculate_los(&self, params: ProfileParams, profiles_flat: &[f32]) -> Vec<f32> {
        let num_profiles = (profiles_flat.len() as u32) / (params.points_per_profile + 2);
        if num_profiles == 0 {
            return Vec::new();
        }

        let out_bytes = (num_profiles as usize * 4) as wgpu::BufferAddress;
        let profiles_bytes = (profiles_flat.len() * 4) as wgpu::BufferAddress;

        let params_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Params Buffer"),
            size: std::mem::size_of::<ProfileParams>() as wgpu::BufferAddress,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let profiles_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Profiles Buffer"),
            size: profiles_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let out_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Out Buffer"),
            size: out_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });

        let staging_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Staging Buffer"),
            size: out_bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("LOS Bind Group"),
            layout: &self.bind_group_layout,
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

        let mut p = params;
        p.num_profiles = num_profiles;
        self.queue
            .write_buffer(&params_buf, 0, bytemuck::cast_slice(&[p]));
        self.queue
            .write_buffer(&profiles_buf, 0, bytemuck::cast_slice(profiles_flat));

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("LOS Encoder"),
            });

        {
            let mut cpass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("LOS Pass"),
                timestamp_writes: None,
            });
            cpass.set_pipeline(&self.pipeline);
            cpass.set_bind_group(0, &bind_group, &[]);
            let workgroups = num_profiles.div_ceil(64);
            cpass.dispatch_workgroups(workgroups, 1, 1);
        }

        encoder.copy_buffer_to_buffer(&out_buf, 0, &staging_buf, 0, out_bytes);
        self.queue.submit(Some(encoder.finish()));

        let slice = staging_buf.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        if let Ok(Ok(())) = rx.recv() {
            let result: Option<Vec<f32>> = slice
                .get_mapped_range()
                .ok()
                .map(|data| bytemuck::cast_slice(&data).to_vec());
            staging_buf.unmap();
            result.unwrap_or_default()
        } else {
            Vec::new()
        }
    }
}

// ============================================================================
// Synthetic Profile Generators
// ============================================================================

enum TerrainType {
    Flat,
    Rolling,
    ObstructedRidge,
}

/// Synthetic ground profile of `points` elevations in metres (about 100 m base).
fn generate_profile(points: usize, terrain: &TerrainType) -> Vec<f64> {
    match terrain {
        TerrainType::Flat => vec![100.0; points],
        TerrainType::Rolling => (0..points)
            .map(|i| {
                let x = i as f64 / (points - 1) as f64;
                100.0 + 30.0 * (x * std::f64::consts::PI * 4.0).sin()
            })
            .collect(),
        TerrainType::ObstructedRidge => (0..points)
            .map(|i| {
                let x = i as f64 / (points - 1) as f64;
                let ridge = (-((x - 0.5) / 0.1).powi(2)).exp() * 150.0;
                100.0 + ridge
            })
            .collect(),
    }
}

/// Builds `num_profiles` profiles in both forms: per-profile `f64` vectors for the CPU models and
/// one packed `f32` buffer ([step_m, point_count, elevations...] each) for the GPU kernels.
fn build_batch(
    num_profiles: usize,
    points_per_profile: usize,
    step_m: f64,
    terrain: TerrainType,
) -> (Vec<Vec<f64>>, Vec<f32>) {
    let mut cpu_profiles = Vec::with_capacity(num_profiles);
    let stride = points_per_profile + 2;
    let mut flat = Vec::with_capacity(num_profiles * stride);

    for idx in 0..num_profiles {
        // Slightly vary elevations so compiler cannot optimize away
        let base = generate_profile(points_per_profile, &terrain);
        let varied: Vec<f64> = base
            .into_iter()
            .enumerate()
            .map(|(i, h)| h + ((idx * 17 + i * 31) % 10) as f64 * 0.1)
            .collect();

        flat.push(step_m as f32);
        flat.push(points_per_profile as f32);
        for &h in &varied {
            flat.push(h as f32);
        }

        cpu_profiles.push(varied);
    }

    (cpu_profiles, flat)
}

/// Packed radial-sweep input: per ray [step_m, point_count, elevations (n), zero clutter (n)],
/// the layout the production radial kernel reads.
fn build_radial_batch(num_rays: usize, points_per_ray: usize, step_m: f64) -> Vec<f32> {
    let stride = 2 * points_per_ray + 2;
    let mut flat = Vec::with_capacity(num_rays * stride);

    for ray in 0..num_rays {
        flat.push(step_m as f32);
        flat.push(points_per_ray as f32);
        for pt in 0..points_per_ray {
            let h = 100.0 + 20.0 * ((ray as f32 * 0.1 + pt as f32 * 0.05).sin());
            flat.push(h);
        }
        flat.extend(std::iter::repeat_n(0.0, points_per_ray)); // clutter
    }
    flat
}

// ============================================================================
// Main Benchmark Runner
// ============================================================================

/// Runs `f` for `warmup_iters` untimed calls, then returns the mean seconds per call over
/// `measured_iters` timed calls together with the last result (`measured_iters` must be >= 1).
fn time_fn<F: FnMut() -> R, R>(mut f: F, warmup_iters: usize, measured_iters: usize) -> (f64, R) {
    for _ in 0..warmup_iters {
        std::hint::black_box(f());
    }
    let start = Instant::now();
    let mut res = f();
    for _ in 1..measured_iters {
        res = std::hint::black_box(f());
    }
    let elapsed_secs = start.elapsed().as_secs_f64() / (measured_iters as f64);
    (elapsed_secs, res)
}

fn main() {
    println!("================================================================================");
    println!(" RidgeCast Propagation Benchmark: Full ITM vs GPU Kernel vs Straight LOS");
    println!("================================================================================");

    let instance = wgpu::Instance::default();
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("No WebGPU adapter found");
    let info = adapter.get_info();
    println!(
        "GPU Adapter: {} ({:?}, {:?})",
        info.name, info.device_type, info.backend
    );

    let cpu_threads = rayon::current_num_threads();
    println!("CPU Threads available: {}", cpu_threads);
    println!("--------------------------------------------------------------------------------\n");

    let gpu_engine = GpuEngine::new().expect("Failed to initialize GpuEngine");
    let gpu_los_engine = GpuLosEngine::new(&adapter).expect("Failed to initialize GpuLosEngine");

    let freq_mhz = 915.0;
    let tx_h = 10.0;
    let rx_h = 2.0;
    let step_m = 50.0;

    // ------------------------------------------------------------------------
    // Part 1: Single-Link / Interactive Latency (Points = 32..1024)
    // ------------------------------------------------------------------------
    println!("### PART 1: Single-Link / Per-Profile Latency (1 Profile)");
    println!(
        "{:>10} | {:>16} | {:>16} | {:>18} | {:>18}",
        "Points", "Full ITM (CPU)", "Straight LOS", "LOS (Early Exit)", "Almost-ITM (GPU)"
    );
    println!(
        "{:-<10}-+-{:-<16}-+-{:-<16}-+-{:-<18}-+-{:-<18}",
        "", "", "", "", ""
    );

    for &pts in &[32, 64, 128, 256, 512, 1024] {
        let p_cpu = generate_profile(pts, &TerrainType::ObstructedRidge);
        let mut flat = vec![step_m as f32, pts as f32];
        flat.extend(p_cpu.iter().map(|&h| h as f32));

        // `step_m` stays 0.0 here and below: the spacing is packed into each profile instead.
        let params = ProfileParams {
            freq_mhz: freq_mhz as f32,
            tx_height_m: tx_h as f32,
            rx_height_m: rx_h as f32,
            step_m: 0.0,
            points_per_profile: pts as u32,
            num_profiles: 1,
            _padding: [0; 2],
        };

        // ITM CPU
        let (itm_time, _) = time_fn(
            || calculate_path_loss(freq_mhz, tx_h, rx_h, step_m, &p_cpu),
            50,
            200,
        );

        // Straight LOS Scan (measure 10,000 iters for high sub-microsecond precision)
        let (los_scan_time, _) = time_fn(
            || los_min_clearance(tx_h, rx_h, step_m, &p_cpu),
            500,
            10_000,
        );

        // Straight LOS Early Exit
        let (los_ee_time, _) = time_fn(
            || los_check_early_exit(tx_h, rx_h, step_m, &p_cpu),
            500,
            10_000,
        );

        // GPU dispatch (includes upload, kernel, readback)
        let (gpu_time, _) = time_fn(|| gpu_engine.calculate_propagation(params, &flat), 20, 100);

        println!(
            "{:>10} | {:>13.2} µs | {:>13.1} ns | {:>15.1} ns | {:>15.2} µs",
            pts,
            itm_time * 1_000_000.0,
            los_scan_time * 1_000_000_000.0,
            los_ee_time * 1_000_000_000.0,
            gpu_time * 1_000_000.0,
        );
    }

    // Fixed reference text from the machine these benchmarks were written on; the table above
    // is this run's measurement and wins wherever they disagree.
    println!(
        "\n  Reference (one development machine; trust the table above): for a single profile, CPU ITM takes 1–11 µs; CPU LOS takes 8–250 ns."
    );
    println!("  GPU has ~80–220 µs of driver command submission and readback roundtrip latency.");
    println!(
        "  Thus CPU is 60x–80x faster for a SINGLE point-to-point link, but massive parallelism flips the equation for batches.\n"
    );

    // ------------------------------------------------------------------------
    // Part 2: Batch Throughput Scaling (Points = 64, typical Site Finder profile)
    // ------------------------------------------------------------------------
    println!("### PART 2: Batch Throughput Scaling (Profiles with 64 points, 3.2 km path)");
    println!(
        "{:>10} | {:>15} | {:>15} | {:>15} | {:>15} | {:>15}",
        "Batch Size",
        "ITM 1-Core",
        "ITM Multi-Core",
        "GPU Almost-ITM",
        "GPU Straight LOS",
        "LOS CPU Multi"
    );
    println!(
        "{:-<10}-+-{:-<15}-+-{:-<15}-+-{:-<15}-+-{:-<15}-+-{:-<15}",
        "", "", "", "", "", ""
    );

    let batch_sizes = [100, 1_000, 5_000, 22_680, 50_000];

    for &batch in &batch_sizes {
        let (cpu_profiles, flat) = build_batch(batch, 64, step_m, TerrainType::ObstructedRidge);

        let params = ProfileParams {
            freq_mhz: freq_mhz as f32,
            tx_height_m: tx_h as f32,
            rx_height_m: rx_h as f32,
            step_m: 0.0,
            points_per_profile: 64,
            num_profiles: batch as u32,
            _padding: [0; 2],
        };

        // 1. ITM Single-threaded
        let itm_iters = if batch <= 1_000 {
            5
        } else if batch <= 5_000 {
            2
        } else {
            1
        };
        let (dur_itm_single, _) = time_fn(
            || {
                cpu_profiles
                    .iter()
                    .map(|p| calculate_path_loss(freq_mhz, tx_h, rx_h, step_m, p))
                    .collect::<Vec<_>>()
            },
            1,
            itm_iters,
        );
        let itm_single = format!("{:.1} ms", dur_itm_single * 1000.0);

        // 2. ITM Multi-threaded (Rayon)
        let itm_multi_iters = if batch <= 5_000 { 5 } else { 2 };
        let (dur_itm_multi, _) = time_fn(
            || {
                cpu_profiles
                    .par_iter()
                    .map(|p| calculate_path_loss(freq_mhz, tx_h, rx_h, step_m, p))
                    .collect::<Vec<_>>()
            },
            1,
            itm_multi_iters,
        );
        let itm_multi = format!("{:.1} ms", dur_itm_multi * 1000.0);

        // 3. GPU Almost-ITM kernel (full roundtrip)
        let gpu_iters = if batch <= 5_000 { 10 } else { 5 };
        let (dur_gpu, _) = time_fn(
            || gpu_engine.calculate_propagation(params, &flat),
            3,
            gpu_iters,
        );
        let gpu_str = format!("{:.2} ms", dur_gpu * 1000.0);

        // 4. GPU Straight LOS kernel
        let (dur_gpu_los, _) =
            time_fn(|| gpu_los_engine.calculate_los(params, &flat), 3, gpu_iters);
        let gpu_los_str = format!("{:.2} ms", dur_gpu_los * 1000.0);

        // 5. Straight LOS CPU Multi-threaded
        let (dur_los_multi, _) = time_fn(
            || {
                cpu_profiles
                    .par_iter()
                    .map(|p| los_path_loss(freq_mhz, tx_h, rx_h, step_m, p))
                    .collect::<Vec<_>>()
            },
            3,
            10,
        );
        let los_multi_str = format!("{:.2} ms", dur_los_multi * 1000.0);

        println!(
            "{:>10} | {:>15} | {:>15} | {:>15} | {:>15} | {:>15}",
            batch, itm_single, itm_multi, gpu_str, gpu_los_str, los_multi_str
        );
    }

    // ------------------------------------------------------------------------
    // Part 3: Radial Sweep (Site Finder candidate evaluation)
    // 360 rays x 63 rings = 22,680 link evaluations
    // ------------------------------------------------------------------------
    println!(
        "\n### PART 3: Site Finder Radial Sweep (360 rays × 63 rings = 22,680 link evaluations)"
    );
    {
        let rays_flat = build_radial_batch(360, 64, step_m);
        let (cpu_rays, _) = build_batch(360, 64, step_m, TerrainType::Rolling);

        let params = ProfileParams {
            freq_mhz: freq_mhz as f32,
            tx_height_m: tx_h as f32,
            rx_height_m: rx_h as f32,
            step_m: 0.0,
            points_per_profile: 64,
            num_profiles: 360,
            _padding: [0; 2],
        };

        // 1. Full ITM CPU (Multi-threaded Rayon, one evaluation per prefix of 2..=64 points,
        //    i.e. the 63 rings)
        let (dur_itm_radial, _) = time_fn(
            || {
                (0..360)
                    .into_par_iter()
                    .map(|r| {
                        let ray = &cpu_rays[r];
                        let mut losses = Vec::with_capacity(63);
                        for ring in 2..=64 {
                            let sub = &ray[0..ring];
                            losses.push(
                                calculate_path_loss(freq_mhz, tx_h, rx_h, step_m, sub).path_loss_db,
                            );
                        }
                        losses
                    })
                    .collect::<Vec<_>>()
            },
            1,
            2,
        );

        // 2. GPU Radial Pipeline (`calculate_propagation_radial`)
        let (dur_gpu_radial, results) = time_fn(
            || gpu_engine.calculate_propagation_radial(params, &rays_flat),
            5,
            20,
        );
        assert_eq!(results.len(), 360 * 63);

        // 3. CPU Straight LOS Radial Sweep (Multi-threaded)
        let (dur_los_radial, _) = time_fn(
            || {
                (0..360)
                    .into_par_iter()
                    .map(|r| {
                        let ray = &cpu_rays[r];
                        let mut losses = Vec::with_capacity(63);
                        for ring in 2..=64 {
                            let sub = &ray[0..ring];
                            losses.push(los_path_loss(freq_mhz, tx_h, rx_h, step_m, sub));
                        }
                        losses
                    })
                    .collect::<Vec<_>>()
            },
            3,
            10,
        );

        println!(
            "  - Full ITM CPU ({} cores parallel): {:>8.2} ms ({:>10.0} links/sec)",
            cpu_threads,
            dur_itm_radial * 1000.0,
            22680.0 / dur_itm_radial
        );
        println!(
            "  - CPU Straight LOS ({} cores parallel): {:>8.2} ms ({:>10.0} links/sec)",
            cpu_threads,
            dur_los_radial * 1000.0,
            22680.0 / dur_los_radial
        );
        println!(
            "  - GPU Almost-ITM Radial Dispatch:     {:>8.2} ms ({:>10.0} links/sec)",
            dur_gpu_radial * 1000.0,
            22680.0 / dur_gpu_radial
        );

        let speedup_over_itm = dur_itm_radial / dur_gpu_radial;
        println!(
            "\n  ==> GPU Almost-ITM is {:.1}x faster than Full ITM (parallel CPU) for Site Finder sweeps!",
            speedup_over_itm
        );
    }

    // ------------------------------------------------------------------------
    // Part 4: Terrain Type Sensitivity (Clear LOS vs Obstructed Ridge)
    // ------------------------------------------------------------------------
    println!("\n### PART 4: Terrain Type Sensitivity (5,000 profiles × 64 points)");
    println!(
        "{:>20} | {:>16} | {:>16} | {:>16}",
        "Terrain Type", "Full ITM (Multi)", "Almost-ITM (GPU)", "Straight LOS (Multi)"
    );
    println!("{:-<20}-+-{:-<16}-+-{:-<16}-+-{:-<16}", "", "", "", "");

    for (name, ttype) in [
        ("Flat (Pure LOS)", TerrainType::Flat),
        ("Rolling Terrain", TerrainType::Rolling),
        ("Obstructed Ridge", TerrainType::ObstructedRidge),
    ] {
        let (cpu_profiles, flat) = build_batch(5000, 64, step_m, ttype);
        let params = ProfileParams {
            freq_mhz: freq_mhz as f32,
            tx_height_m: tx_h as f32,
            rx_height_m: rx_h as f32,
            step_m: 0.0,
            points_per_profile: 64,
            num_profiles: 5000,
            _padding: [0; 2],
        };

        let (itm_dur, _) = time_fn(
            || {
                cpu_profiles
                    .par_iter()
                    .map(|p| calculate_path_loss(freq_mhz, tx_h, rx_h, step_m, p))
                    .collect::<Vec<_>>()
            },
            1,
            3,
        );

        let (gpu_dur, _) = time_fn(|| gpu_engine.calculate_propagation(params, &flat), 3, 10);

        let (los_dur, _) = time_fn(
            || {
                cpu_profiles
                    .par_iter()
                    .map(|p| los_path_loss(freq_mhz, tx_h, rx_h, step_m, p))
                    .collect::<Vec<_>>()
            },
            3,
            10,
        );

        println!(
            "{:>20} | {:>13.1} ms | {:>13.2} ms | {:>13.2} ms",
            name,
            itm_dur * 1000.0,
            gpu_dur * 1000.0,
            los_dur * 1000.0,
        );
    }

    println!("\n================================================================================");
    println!(" Summary of Performance Characteristics (reference figures from one development");
    println!(" machine; the measurements printed above are authoritative for this one):");
    println!(" 1. Full ITM (CPU): ~15–35 µs per link on 1 core. Heavy math, branches, FFI.");
    println!(
        "    With multi-core Rayon, achieves ~25,000–80,000 profiles/sec on modern desktop CPUs."
    );
    println!(
        " 2. Straight LOS (CPU): ~0.05–0.5 µs per link. Simple arithmetic with 4/3 earth bulge."
    );
    println!(
        "    With multi-core Rayon, achieves ~2,000,000–10,000,000 profiles/sec (~50x-100x faster than ITM)."
    );
    println!(" 3. Almost-ITM GPU Kernel: ~100–300 µs fixed dispatch/readback latency floor,");
    println!("    but processes tens of thousands of profiles in parallel in ~1–5 ms.");
    println!("    Throughput reaches 5,000,000–15,000,000 profiles/sec on dedicated GPUs.");
    println!("================================================================================");
}
