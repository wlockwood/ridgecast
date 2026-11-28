//! Standalone numeric LiDAR surface compiler experiment; never writes geodata.
//! Production provenance, corrupt-node rollback, encoding and publication are excluded.
//! Run run.ps1 with -DatasetDirectory pointing to an EPSG:3857 EPT cache directory.
//! -Adapter selects a name substring; default selection prefers a discrete GPU.
//! -Workers sweeps 1/4/8/the requested count. No speed assertion assumes a CPU/GPU ratio.
//! Real fixtures cap at 32 nodes/64 MiB and are explicitly partial acquisitions.
//! Both paths use precise CPU mapping. GPU finishing must agree within 1 mm
//! with f64 CPU finishing, with exact NoData masks.
//! warm_recommendation requires a 15% margin across observed timing ranges;
//! it is an experimental heuristic, not the application backend policy.
const NODATA: f32 = -9999.0;
use rayon::prelude::*;
use std::{borrow::Cow, fs, hint::black_box, io::Cursor, path::Path, time::Instant};

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Point {
    cell: u32,
    z: f32,
    ground: u32,
    padding: u32,
}

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    layout: wgpu::BindGroupLayout,
    pipelines: Vec<wgpu::ComputePipeline>,
    timestamps: Option<wgpu::QuerySet>,
    startup_ms: f64,
}
struct Buffers {
    params: wgpu::Buffer,
    points: wgpu::Buffer,
    output: wgpu::Buffer,
    staging: wgpu::Buffer,
    query: wgpu::Buffer,
    ab: wgpu::BindGroup,
    ba: wgpu::BindGroup,
    width: usize,
    height: usize,
    query_offset: u64,
}
struct ResultGrid {
    values: Vec<[f32; 3]>,
    wall_ms: f64,
    kernel_ms: Option<f64>,
}
impl Gpu {
    fn new() -> Self {
        let started = Instant::now();
        let instance = wgpu::Instance::default();
        let requested = std::env::var("RIDGECAST_BENCH_ADAPTER")
            .unwrap_or_default()
            .to_lowercase();
        let mut adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()));
        adapters.sort_by_key(|a| match a.get_info().device_type {
            wgpu::DeviceType::DiscreteGpu => 0,
            wgpu::DeviceType::IntegratedGpu => 1,
            _ => 2,
        });
        let adapter = adapters
            .into_iter()
            .find(|a| {
                a.get_info().name.to_lowercase().contains(&requested)
                    && a.get_info().device_type != wgpu::DeviceType::Cpu
            })
            .expect("Requested GPU adapter unavailable; a skipped benchmark is not evidence");
        println!("adapter={:?}", adapter.get_info());
        let features = adapter.features() & wgpu::Features::TIMESTAMP_QUERY;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_features: features,
            ..Default::default()
        }))
        .expect("GPU device creation failed");
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Numeric surface experiment"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!("surface.wgsl"))),
        });
        let entries: Vec<_> = (0..7)
            .map(|binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: if binding == 0 {
                        wgpu::BufferBindingType::Uniform
                    } else {
                        wgpu::BufferBindingType::Storage {
                            read_only: binding == 1 || binding == 3,
                        }
                    },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            })
            .collect();
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipelines = [
            "initialize",
            "bin",
            "materialize",
            "fill_first",
            "fill_ground",
            "bracket_rows",
            "bracket_columns",
            "finish",
        ]
        .iter()
        .map(|name| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(name),
                layout: Some(&pipeline_layout),
                module: &shader,
                entry_point: Some(name),
                cache: None,
                compilation_options: Default::default(),
            })
        })
        .collect();
        let timestamps = (!features.is_empty()).then(|| {
            device.create_query_set(&wgpu::QuerySetDescriptor {
                label: None,
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            })
        });
        Self {
            device,
            queue,
            layout,
            pipelines,
            timestamps,
            startup_ms: started.elapsed().as_secs_f64() * 1000.0,
        }
    }
    fn buffers(&self, capacity: usize, width: usize, height: usize) -> Buffers {
        let create = |size, usage| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let cells = (width * height) as u64;
        assert!(
            capacity.max(1) * 16 <= self.device.limits().max_storage_buffer_binding_size as usize
        );
        let params = create(
            32,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let points = create(
            capacity.max(1) as u64 * 16,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        );
        let atomic = create(cells * 8, wgpu::BufferUsages::STORAGE);
        let a = create(cells * 8, wgpu::BufferUsages::STORAGE);
        let b = create(cells * 8, wgpu::BufferUsages::STORAGE);
        let estimates = create(cells * 8, wgpu::BufferUsages::STORAGE);
        let output = create(
            cells * 12,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        );
        let query_offset = (cells * 12 + 7) & !7;
        let staging = create(
            query_offset + 16,
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        let query = create(
            16,
            wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
        );
        let group = |source: &wgpu::Buffer, target: &wgpu::Buffer| {
            let buffers = [
                &params, &points, &atomic, source, target, &estimates, &output,
            ];
            let entries: Vec<_> = buffers
                .iter()
                .enumerate()
                .map(|(binding, buffer)| wgpu::BindGroupEntry {
                    binding: binding as u32,
                    resource: buffer.as_entire_binding(),
                })
                .collect();
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &entries,
            })
        };
        let ab = group(&a, &b);
        let ba = group(&b, &a);
        Buffers {
            params,
            points,
            output,
            staging,
            query,
            ab,
            ba,
            width,
            height,
            query_offset,
        }
    }
    fn run(&self, buffers: &Buffers, points: &[Point], span: usize) -> ResultGrid {
        let started = Instant::now();
        let params = [
            buffers.width as u32,
            buffers.height as u32,
            points.len() as u32,
            span as u32,
            u32::from(points.iter().any(|p| p.ground != 0)),
            0,
            0,
            0,
        ];
        self.queue
            .write_buffer(&buffers.params, 0, bytemuck::cast_slice(&params));
        if !points.is_empty() {
            self.queue
                .write_buffer(&buffers.points, 0, bytemuck::cast_slice(points));
        }
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let cells = buffers.width * buffers.height;
        let passes = [
            (0, &buffers.ab, cells),
            (1, &buffers.ab, points.len()),
            (2, &buffers.ba, cells),
            (3, &buffers.ab, cells),
            (4, &buffers.ba, cells),
            (4, &buffers.ab, cells),
            (5, &buffers.ba, buffers.height),
            (6, &buffers.ba, buffers.width),
            (7, &buffers.ba, cells),
        ];
        for (number, (pipeline, group, work)) in passes.into_iter().enumerate() {
            let timestamp_writes = self.timestamps.as_ref().and_then(|query_set| {
                (number == 0 || number == 8).then_some(wgpu::ComputePassTimestampWrites {
                    query_set,
                    beginning_of_pass_write_index: (number == 0).then_some(0),
                    end_of_pass_write_index: (number == 8).then_some(1),
                })
            });
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: None,
                timestamp_writes,
            });
            pass.set_pipeline(&self.pipelines[pipeline]);
            pass.set_bind_group(0, group, &[]);
            let groups = work.max(1).div_ceil(128) as u32;
            pass.dispatch_workgroups(groups.min(65535), groups.div_ceil(65535), 1);
        }
        let length = cells as u64 * 12;
        encoder.copy_buffer_to_buffer(&buffers.output, 0, &buffers.staging, 0, length);
        if let Some(queries) = &self.timestamps {
            encoder.resolve_query_set(queries, 0..2, &buffers.query, 0);
            encoder.copy_buffer_to_buffer(
                &buffers.query,
                0,
                &buffers.staging,
                buffers.query_offset,
                16,
            );
        }
        self.queue.submit(Some(encoder.finish()));
        let slice = buffers.staging.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("GPU poll failed");
        rx.recv().unwrap().expect("GPU readback failed");
        let mapped = slice.get_mapped_range().expect("GPU mapping unavailable");
        let values = bytemuck::cast_slice::<u8, [f32; 3]>(&mapped[..length as usize]).to_vec();
        let kernel_ms = self.timestamps.as_ref().map(|_| {
            let raw = &mapped[buffers.query_offset as usize..][..16];
            let start = u64::from_le_bytes(raw[..8].try_into().unwrap());
            let end = u64::from_le_bytes(raw[8..].try_into().unwrap());
            (end - start) as f64 * self.queue.get_timestamp_period() as f64 / 1_000_000.0
        });
        drop(mapped);
        buffers.staging.unmap();
        ResultGrid {
            values,
            wall_ms: started.elapsed().as_secs_f64() * 1000.0,
            kernel_ms,
        }
    }
    fn compile(&self, points: &[Point], width: usize, height: usize, span: usize) -> Vec<[f32; 3]> {
        self.run(&self.buffers(points.len(), width, height), points, span)
            .values
    }
}

// Independent CPU reference: f64 finishing arithmetic follows surface.rs.
// Binning is partitioned by cell ranges, so this is a parallel CPU comparison.
fn cpu_compile(
    pool: &rayon::ThreadPool,
    points: &[Point],
    width: usize,
    height: usize,
    span: usize,
) -> Vec<[f32; 3]> {
    pool.install(|| {
        let cells = width * height;
        let classified = points.iter().any(|p| p.ground != 0);
        let mut grid = vec![[NODATA; 2]; cells];
        let shard = 16_384;
        let mut buckets = vec![Vec::new(); cells.div_ceil(shard)];
        for p in points {
            if (p.cell as usize) < cells {
                buckets[p.cell as usize / shard].push(*p);
            }
        }
        grid.par_chunks_mut(shard)
            .zip(buckets.par_iter())
            .enumerate()
            .for_each(|(number, (grid, points))| {
                for p in points {
                    let cell = &mut grid[p.cell as usize - number * shard];
                    if cell[0] == NODATA || p.z > cell[0] {
                        cell[0] = p.z;
                    }
                    if (!classified || p.ground != 0) && (cell[1] == NODATA || p.z < cell[1]) {
                        cell[1] = p.z;
                    }
                }
            });
        drop(buckets);
        let mut scratch = vec![[NODATA; 2]; cells];
        for pass in 0..3 {
            let fill_top = pass == 0 && grid.iter().any(|c| c[0] == NODATA);
            let fill_ground = grid.iter().any(|c| c[1] == NODATA);
            if !fill_top && !fill_ground {
                break;
            }
            scratch.par_iter_mut().enumerate().for_each(|(i, out)| {
                *out = grid[i];
                for (plane, radius, fill) in [(0, 2, fill_top), (1, 4, fill_ground)] {
                    if !fill || out[plane] != NODATA {
                        continue;
                    }
                    let row = i / width;
                    let col = i % width;
                    let mut sum = 0.0_f64;
                    let mut count = 0u32;
                    for r in row.saturating_sub(radius)..=(row + radius).min(height - 1) {
                        for c in col.saturating_sub(radius)..=(col + radius).min(width - 1) {
                            let z = grid[r * width + c][plane];
                            if z != NODATA {
                                sum += f64::from(z);
                                count += 1;
                            }
                        }
                    }
                    if count != 0 {
                        out[plane] = (sum / f64::from(count)) as f32;
                    }
                }
            });
            std::mem::swap(&mut grid, &mut scratch);
        }
        drop(scratch);
        if span > 0 && grid.iter().any(|c| c[1] == NODATA) {
            let mut sums = vec![0.0_f64; cells];
            let mut counts = vec![0u8; cells];
            for (lines, length, stride, start_stride) in
                [(height, width, 1, width), (width, height, width, 1)]
            {
                for line in 0..lines {
                    let start = line * start_stride;
                    let mut pos = 0;
                    while pos < length {
                        if grid[start + pos * stride][1] != NODATA {
                            pos += 1;
                            continue;
                        }
                        let gap = pos;
                        while pos < length && grid[start + pos * stride][1] == NODATA {
                            pos += 1;
                        }
                        if gap == 0 || pos == length || pos - (gap - 1) > span + 1 {
                            continue;
                        }
                        let before = gap - 1;
                        let distance = pos - before;
                        let a = f64::from(grid[start + before * stride][1]);
                        let b = f64::from(grid[start + pos * stride][1]);
                        for target in gap..pos {
                            let index = start + target * stride;
                            sums[index] += a + (b - a) * (target - before) as f64 / distance as f64;
                            counts[index] += 1;
                        }
                    }
                }
            }
            grid.par_iter_mut().enumerate().for_each(|(i, cell)| {
                if counts[i] != 0 {
                    cell[1] = (sums[i] / f64::from(counts[i])) as f32;
                }
            });
        }
        grid.into_par_iter()
            .map(|cell| {
                [
                    cell[0],
                    cell[1],
                    if cell.contains(&NODATA) {
                        NODATA
                    } else {
                        (cell[0] - cell[1]).max(0.0)
                    },
                ]
            })
            .collect()
    })
}

fn compare(cpu: &[[f32; 3]], gpu: &[[f32; 3]]) -> f32 {
    assert_eq!(cpu.len(), gpu.len());
    let mut maximum = 0.0_f32;
    for (index, (a, b)) in cpu.iter().zip(gpu).enumerate() {
        for plane in 0..3 {
            assert_eq!(
                a[plane] == NODATA,
                b[plane] == NODATA,
                "NoData mismatch at cell {index}, plane {plane}"
            );
            assert!(a[plane].is_finite() && b[plane].is_finite());
            maximum = maximum.max((a[plane] - b[plane]).abs());
        }
    }
    assert!(
        maximum <= 0.001,
        "GPU exceeds 1 mm numeric tolerance: {maximum} m"
    );
    maximum
}

fn workers(n: usize) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(n)
        .build()
        .unwrap()
}

fn dense_points(side: usize) -> Vec<Point> {
    let mut points = Vec::new();
    for row in 0..side {
        for col in 0..side {
            let z = 100.0 + (row % 512) as f32 * 0.125 + (col % 512) as f32 * 0.03125;
            let cell = (row * side + col) as u32;
            points.push(Point {
                cell,
                z: z + 12.0,
                ground: 0,
                padding: 0,
            });
            // 32x32 roof blocks create real ground gaps while retaining full DSM coverage.
            if (row / 32) % 3 != 1 || (col / 32) % 3 != 1 {
                points.push(Point {
                    cell,
                    z,
                    ground: 1,
                    padding: 0,
                });
            }
        }
    }
    points
}

#[test]
fn gpu_matches_parallel_cpu_on_dense_roofs_and_sloping_ground() {
    let points = dense_points(128);
    compare(
        &cpu_compile(&workers(4), &points, 128, 128, 329),
        &Gpu::new().compile(&points, 128, 128, 329),
    );
}

#[test]
fn gpu_retains_unclassified_minimum_return_fallback() {
    let points = [
        Point {
            cell: 0,
            z: -8.0,
            ground: 0,
            padding: 0,
        },
        Point {
            cell: 0,
            z: 3.0,
            ground: 0,
            padding: 0,
        },
    ];
    assert_eq!(
        Gpu::new().compile(&points, 1, 1, 300),
        vec![[3.0, -8.0, 11.0]]
    );
}

#[test]
fn gpu_preserves_missing_cells_when_there_are_no_returns() {
    assert_eq!(Gpu::new().compile(&[], 3, 2, 300), vec![[NODATA; 3]; 6]);
}

#[test]
fn gpu_brackets_enclosed_ground_gaps_and_obeys_span_limit() {
    // Focal passes extend the two donors to cells 12 and 27. At cell 20,
    // interpolation is 0 + 39 * (20 - 12) / (27 - 12) = 20.8 metres.
    let points = [
        Point {
            cell: 0,
            z: 0.0,
            ground: 1,
            padding: 0,
        },
        Point {
            cell: 39,
            z: 39.0,
            ground: 1,
            padding: 0,
        },
    ];
    let gpu = Gpu::new();
    let full = gpu.compile(&points, 40, 1, 300);
    assert!((full[20][1] - 20.8).abs() < 0.001);
    assert_eq!(full[20][0], NODATA);
    assert_eq!(gpu.compile(&points, 40, 1, 5)[20][1], NODATA);
    compare(&cpu_compile(&workers(4), &points, 40, 1, 300), &full);
}

struct Fixture {
    encoded: Vec<Vec<u8>>,
    origin_lat: f64,
    origin_lon: f64,
}

fn mercator(x: f64, y: f64) -> (f64, f64) {
    (
        (2.0 * (y / 6_378_137.0).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees(),
        (x / 6_378_137.0).to_degrees(),
    )
}

fn fixture(directory: &Path) -> Fixture {
    let metadata =
        fs::read_to_string(directory.join("index/ept.json")).expect("Missing cached EPT metadata");
    let compact: String = metadata.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        compact.contains("\"horizontal\":\"3857\"") || compact.contains("\"horizontal\":3857"),
        "This fixture loader currently supports EPSG:3857 only"
    );
    let mut paths: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "laz"))
        .collect();
    paths.sort();
    let seed = paths
        .iter()
        .find(|p| {
            p.file_name().unwrap().to_string_lossy().starts_with("10-")
                && fs::metadata(p).unwrap().len() > 500_000
        })
        .expect("Need a cached depth-10 tile larger than 500 kB");
    let header =
        las::raw::Header::read_from(std::io::BufReader::new(fs::File::open(seed).unwrap()))
            .unwrap();
    let cx = (header.min_x + header.max_x) / 2.0;
    let cy = (header.min_y + header.max_y) / 2.0;
    let (origin_lat, origin_lon) = mercator(cx, cy);
    let extent = 1100.0 / origin_lat.to_radians().cos();
    let mut candidates = Vec::new();
    for path in paths.into_iter().take(4096) {
        let mut file = std::io::BufReader::new(fs::File::open(&path).unwrap());
        let Ok(h) = las::raw::Header::read_from(&mut file) else {
            continue;
        };
        if h.min_x <= cx + extent
            && h.max_x >= cx - extent
            && h.min_y <= cy + extent
            && h.max_y >= cy - extent
        {
            let distance = ((h.min_x + h.max_x) / 2.0 - cx).hypot((h.min_y + h.max_y) / 2.0 - cy);
            candidates.push((distance, path));
        }
    }
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut encoded = Vec::new();
    let mut total = 0;
    for (_, path) in candidates {
        let length = fs::metadata(&path).unwrap().len();
        if total + length > 64 * 1024 * 1024 || length > 8 * 1024 * 1024 {
            continue;
        }
        encoded.push(fs::read(&path).unwrap());
        total += length;
        if encoded.len() == 32 {
            break;
        }
    }
    assert!(!encoded.is_empty());
    println!(
        "fixture_tiles={} encoded_bytes={total} capped_tiles=32 capped_bytes=67108864 acquisition_is_partial=true",
        encoded.len()
    );
    Fixture {
        encoded,
        origin_lat,
        origin_lon,
    }
}

fn prepare(pool: &rayon::ThreadPool, fixture: &Fixture, side: usize) -> Vec<Point> {
    let resolution = 0.9144;
    let half = side as f64 * resolution / 2.0;
    let phi0 = fixture.origin_lat.to_radians();
    let lambda0 = fixture.origin_lon.to_radians();
    let (sin0, cos0) = phi0.sin_cos();
    let pieces: Vec<Vec<Point>> = pool.install(|| fixture.encoded.par_iter().map(|bytes| {
        let mut reader = las::Reader::new(Cursor::new(bytes.clone())).unwrap();
        let mut accepted = Vec::new();
        for point in reader.points() {
            let p = point.expect("Corrupt fixture tile: benchmark must fail rather than publish partial results");
            let class = u8::from(p.classification); let z = p.z as f32;
            if p.is_withheld || class == 7 || class == 18 || !p.x.is_finite() || !p.y.is_finite() || !z.is_finite() || z == NODATA { continue; }
            let (lat, lon) = mercator(p.x, p.y);
            let phi = lat.to_radians(); let dl = lon.to_radians() - lambda0;
            let cos_c = sin0 * phi.sin() + cos0 * phi.cos() * dl.cos();
            let c = cos_c.clamp(-1.0, 1.0).acos();
            let k = if c.abs() < 1e-12 { 1.0 } else { c / c.sin() };
            let x = 6_371_008.8 * k * phi.cos() * dl.sin();
            let y = 6_371_008.8 * k * (cos0 * phi.sin() - sin0 * phi.cos() * dl.cos());
            if x < -half || x >= half || y > half || y <= -half { continue; }
            let col = ((x + half) / resolution) as usize; let row = ((half - y) / resolution) as usize;
            if col < side && row < side { accepted.push(Point { cell: (row * side + col) as u32, z, ground: u32::from(class == 2), padding: 0 }); }
        }
        accepted
    }).collect());
    pieces.into_iter().flatten().collect()
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

#[test]
#[ignore = "Hardware/cache benchmark; run run.ps1 with -DatasetDirectory"]
fn benchmark_real_cached_lidar() {
    let path = std::env::var("RIDGECAST_BENCH_DATASET").expect("RIDGECAST_BENCH_DATASET required");
    let trials = std::env::var("RIDGECAST_BENCH_TRIALS")
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let maximum_workers = std::env::var("RIDGECAST_BENCH_WORKERS")
        .unwrap()
        .parse::<usize>()
        .unwrap();
    assert!((3..=15).contains(&trials) && (1..=64).contains(&maximum_workers));
    let fixture_start = Instant::now();
    let fixture = fixture(Path::new(&path));
    println!(
        "fixture_load_ms={:.3} logical_processors={} trials={trials}",
        fixture_start.elapsed().as_secs_f64() * 1000.0,
        std::thread::available_parallelism().unwrap()
    );
    let gpu = Gpu::new();
    println!("gpu_startup_ms={:.3}", gpu.startup_ms);
    let mut counts = vec![1, 4, 8, maximum_workers];
    counts.retain(|n| *n <= maximum_workers);
    counts.sort();
    counts.dedup();
    for side in [256, 1024, 2048] {
        let reference_pool = workers(maximum_workers);
        let points = prepare(&reference_pool, &fixture, side);
        assert!(!points.is_empty());
        let allocation_start = Instant::now();
        let buffers = gpu.buffers(points.len(), side, side);
        println!(
            "case side={side} points={} gpu_buffer_allocation_ms={:.3}",
            points.len(),
            allocation_start.elapsed().as_secs_f64() * 1000.0
        );
        let reference = cpu_compile(&reference_pool, &points, side, side, 329);
        let initial = gpu.run(&buffers, &points, 329);
        let error = compare(&reference, &initial.values);
        println!("correctness side={side} max_error_m={error:.9} exact_nodata=true");
        let missing_top = reference.iter().filter(|c| c[0] == NODATA).count();
        let missing_ground = reference.iter().filter(|c| c[1] == NODATA).count();
        println!(
            "shape side={side} final_missing_top={missing_top} final_missing_ground={missing_ground} cells={}",
            side * side
        );
        // Warm both paths before measuring; init/allocation are reported separately.
        for _ in 0..2 {
            black_box(gpu.run(&buffers, &points, 329));
        }
        let mut gpu_wall = Vec::new();
        let mut kernel = Vec::new();
        for _ in 0..trials {
            let result = gpu.run(&buffers, &points, 329);
            gpu_wall.push(result.wall_ms);
            if let Some(ms) = result.kernel_ms {
                kernel.push(ms);
            }
            black_box(result.values);
        }
        let wall = median(&mut gpu_wall);
        let kernel_median = if kernel.is_empty() {
            f64::NAN
        } else {
            median(&mut kernel)
        };
        println!(
            "gpu side={side} wall_ms={wall:.3} kernel_ms={kernel_median:.3} min_ms={:.3} max_ms={:.3}",
            gpu_wall[0],
            gpu_wall[gpu_wall.len() - 1]
        );
        for count in &counts {
            let pool = workers(*count);
            black_box(cpu_compile(&pool, &points, side, side, 329));
            let mut cpu = Vec::new();
            let mut cpu_total = Vec::new();
            let mut prep = Vec::new();
            let mut hybrid = Vec::new();
            let mut hybrid_gpu = Vec::new();
            for trial in 0..trials {
                // Alternate order to reduce systematic first/second-path bias.
                let cpu_job = || {
                    let total_start = Instant::now();
                    let next = prepare(&pool, &fixture, side);
                    let core_start = Instant::now();
                    let result = cpu_compile(&pool, &next, side, side, 329);
                    let core_ms = core_start.elapsed().as_secs_f64() * 1000.0;
                    let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;
                    black_box(result);
                    (core_ms, total_ms)
                };
                if trial % 2 == 0 {
                    let (core, total) = cpu_job();
                    cpu.push(core);
                    cpu_total.push(total);
                }
                let start = Instant::now();
                let next = prepare(&pool, &fixture, side);
                let prep_ms = start.elapsed().as_secs_f64() * 1000.0;
                let result = gpu.run(&buffers, &next, 329);
                hybrid_gpu.push(result.wall_ms);
                black_box(result.values);
                hybrid.push(start.elapsed().as_secs_f64() * 1000.0);
                prep.push(prep_ms);
                if trial % 2 != 0 {
                    let (core, total) = cpu_job();
                    cpu.push(core);
                    cpu_total.push(total);
                }
            }
            let cpu_ms = median(&mut cpu);
            let total_ms = median(&mut cpu_total);
            let prep_ms = median(&mut prep);
            let hybrid_ms = median(&mut hybrid);
            let hybrid_gpu_ms = median(&mut hybrid_gpu);
            let cpu_min = cpu_total[0];
            let hybrid_max = hybrid[hybrid.len() - 1];
            let recommendation = if cpu_min / hybrid_max >= 1.15 {
                "gpu"
            } else {
                "cpu"
            };
            println!(
                "cpu side={side} workers={count} core_ms={cpu_ms:.3} min_ms={:.3} max_ms={:.3} prepare_ms={prep_ms:.3} cpu_total_ms={total_ms:.3} hybrid_total_ms={hybrid_ms:.3} hybrid_gpu_ms={hybrid_gpu_ms:.3} core_gpu_speedup={:.3} total_speedup={:.3}",
                cpu[0],
                cpu[cpu.len() - 1],
                cpu_ms / hybrid_gpu_ms,
                total_ms / hybrid_ms
            );
            println!(
                "decision side={side} workers={count} warm_recommendation={recommendation} cpu_total_range_ms={:.3},{:.3} hybrid_total_range_ms={:.3},{:.3} cold_gpu_total_ms={:.3}",
                cpu_min,
                cpu_total[cpu_total.len() - 1],
                hybrid[0],
                hybrid_max,
                hybrid_ms + gpu.startup_ms
            );
        }
        // An explicit pipeline comparison on identical repeated crop jobs.
        let jobs = 6;
        let pool = workers(maximum_workers);
        let cpu_start = Instant::now();
        for _ in 0..jobs {
            let p = prepare(&pool, &fixture, side);
            black_box(cpu_compile(&pool, &p, side, side, 329));
        }
        let cpu_ms = cpu_start.elapsed().as_secs_f64() * 1000.0;
        let serial_start = Instant::now();
        for _ in 0..jobs {
            let p = prepare(&pool, &fixture, side);
            black_box(gpu.run(&buffers, &p, 329));
        }
        let serial_ms = serial_start.elapsed().as_secs_f64() * 1000.0;
        let pipeline_start = Instant::now();
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let pool = &pool;
            let fixture = &fixture;
            scope.spawn(move || {
                for _ in 0..jobs {
                    tx.send(prepare(pool, fixture, side)).unwrap();
                }
            });
            for p in rx {
                black_box(gpu.run(&buffers, &p, 329));
            }
        });
        let pipeline_ms = pipeline_start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "pipeline side={side} workers={maximum_workers} jobs={jobs} cpu_batch_ms={cpu_ms:.3} serial_hybrid_ms={serial_ms:.3} pipelined_hybrid_ms={pipeline_ms:.3} overlap_speedup={:.3} versus_cpu_speedup={:.3} cold_pipeline_ms={:.3}",
            serial_ms / pipeline_ms,
            cpu_ms / pipeline_ms,
            pipeline_ms + gpu.startup_ms
        );
    }
    // Dense numeric-only cases prevent a sparse/partial acquisition from defining
    // the decision. These deliberately have no LAZ/decode timing claim.
    for side in [256, 1024] {
        let points = dense_points(side);
        let buffers = gpu.buffers(points.len(), side, side);
        let reference = cpu_compile(&workers(maximum_workers), &points, side, side, 329);
        compare(&reference, &gpu.run(&buffers, &points, 329).values);
        let mut wall = Vec::new();
        for _ in 0..trials {
            wall.push(gpu.run(&buffers, &points, 329).wall_ms);
        }
        let gpu_ms = median(&mut wall);
        for count in &counts {
            let pool = workers(*count);
            let mut cpu = Vec::new();
            for _ in 0..trials {
                let start = Instant::now();
                black_box(cpu_compile(&pool, &points, side, side, 329));
                cpu.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            let cpu_ms = median(&mut cpu);
            println!(
                "dense side={side} points={} workers={count} cpu_ms={cpu_ms:.3} gpu_wall_ms={gpu_ms:.3} gpu_speedup={:.3}",
                points.len(),
                cpu_ms / gpu_ms
            );
        }
    }
}

#[test]
fn gpu_bins_negative_elevations_and_keeps_only_classified_ground() {
    // Catches unsigned-float ordering and admitting canopy as classified ground.
    let points = [
        Point {
            cell: 0,
            z: -8.0,
            ground: 0,
            padding: 0,
        },
        Point {
            cell: 0,
            z: -2.0,
            ground: 1,
            padding: 0,
        },
        Point {
            cell: 0,
            z: 3.0,
            ground: 0,
            padding: 0,
        },
    ];
    let got = Gpu::new().compile(&points, 1, 1, 300);
    assert_eq!(got, vec![[3.0, -2.0, 5.0]]);
}
