# Performance and optimization

RidgeCast improves performance by reusing completed work, sharing decoded data,
running independent jobs concurrently, and using GPU compute where the complete
workload benefits. Full quality CPU propagation remains available independently
of the faster approximation.

LiDAR preparation shares a CPU pool sized to the available logical processors.
Independent surface jobs and point-cloud blocks overlap within the configured
RAM allowance; there is no fixed two-job or eight-tile ceiling. GPU finishing
is selected only when matching saved calibration qualifies it. Full quality Site Finder uses
CPU; Fast uses CPU plus the available GPUs with a matching approximate model.
These are the current application choices; the experiments below also test
configurations that production does not select.

Here, **LiDAR compilation** means converting point returns into surface-height
and ground-height rasters and their cached supporting files, the work shown as
"Building LiDAR surfaces." A build queue/slot permits one independent build to
run at a time. **Fast** is an approximate radio-loss calculation; Full quality
uses the selected propagation model. Their mechanisms are explained below.

This page describes the implemented optimizations and the development-computer
measurements recorded on **2026-10-08**, with map-layer measurements added on
**2026-10-13**, a CPU-scaling smoke check added on **2026-11-13**, and
planning measurements after the engine extraction. The measurements use synthetic inputs and
they do not predict every survey or measure RF accuracy. Detailed benchmark
reports linked below retain the tested scope, source identity and validation.

## Planning and rendering measurements after engine extraction

These Windows development runs used the Rust test profile with debug symbols
disabled. Each entry is the median of three runs. A run warms the operation,
then takes the median of nine timed samples. Times are milliseconds per
operation. The tests use synthetic data and exclude file acquisition.
Report the workload alongside the time when comparing machines.

| Operation | Before | After | Change in time |
|---|---:|---:|---:|
| Viewshed traversal on a 257 × 257 grid | 72.101 | 5.602 | −92.2% |
| Drive log with 128 observations at 16 repeated locations | 11.451 | 1.576 | −86.2% |
| 3D coverage raster with 1,024 cells at 512 × 512 pixels | 13.312 | 5.980 | −55.1% |
| Cold 3D Fresnel mesh for one accepted profile | 0.346 | 0.344 | −0.5% |
| 3D terrain tile with 33 × 33 vertices | 1.544 | 1.571 | +1.8% |
| CPU coverage vertex grid | 51.285 | 53.064 | +3.5% |
| CPU coverage radial sweep | 13.806 | 14.108 | +2.2% |
| 100,000 measured azimuth lookups, 3,600 regular knots, follow-up comparison | 11.812 | 2.977 | −74.8% |

The first seven comparisons bracket the changes in `4957a031`. The viewshed
distributes independent rows across CPU workers. Drive comparisons reuse a
successful prediction only within the same job for an identical path.
The coverage raster fills contiguous spans of fresh pixels together. Tests check
visibility and unknown cells, drive residuals, raster ownership, and terrain
coordinates. Cache reuse depends on the input. A moving receiver may never
repeat a location.

The unchanged pattern lookup initially varied from 9.283 to 10.848 ms across
the two sets. The last row comes from a separate comparison of binary search
with a checked estimate of the adjacent samples. Irregular or shifted cuts
can fall back to binary search. Both paths use the same linear interpolation
in dB. Tests compare interval choices at knots and on both sides of them.

For 50,000 paths of 64 terrain samples each, the propagation example measured
258.4 to 257.9 ms for serial ITM and 11.6 to 10.8 ms with Rayon. On an NVIDIA
GeForce RTX 4070 Ti using Vulkan, the approximate GPU model took 1.72 to
1.58 ms and GPU line of sight took 1.69 to 1.57 ms. Parallel CPU line of
sight took 0.71 to 0.79 ms. These are single batch timings. Machine load
varied substantially during the review. Small differences and single batches
do not establish a speed change. The full desktop benchmark also completed
in 55 seconds with local scratch data.

To repeat these checks in PowerShell, run from the repository root in a
fresh session. The final command explicitly opts into the longer benchmark.

```powershell
$env:CARGO_PROFILE_DEV_DEBUG = "0"
$env:CARGO_PROFILE_TEST_DEBUG = "0"
$env:RIDGECAST_BENCH = "1"
1..3 | ForEach-Object {
    cargo test --workspace --locked --lib -- planning_bench_ overlay_uses_the_accepted_profile --test-threads=1 --nocapture
}
cargo run --locked --example propagation_bench
cargo test --workspace --locked --lib standard_benchmark_measures_representative_workloads -- --ignored --nocapture
```

## Link and coverage calculations

All-pairs link calculations share an unordered path's terrain samples in bounded
parallel chunks, then evaluate both radio directions independently. Categorical
pixels and measured clutter retain their directional sampling at raster boundaries.
Receiver-noise work
and clutter-loss calculations also run on workers. Published links retain their
source/destination order. Surface planning keeps its existing coarse-pruning and
finer-clearance sample grids: a coarse rejection is not proof that the final
full-resolution calculation would reject a link.

Two-way coverage shares profile traversal and clutter preparation for TX and RX,
while keeping directional propagation inputs and cache entries. Radial sweeps
reuse a ray's canopy prefixes. Clutter sampling reuses overlapping half-intervals
only when their sample coordinates match exactly, preserving raster boundary
behavior. Coverage folds equal-resolution node grids directly and reuses receiver
noise evaluations within a stable land-cover revision.

These changes have numerical regression coverage. Their application-wide speedup
has not been measured; terrain availability, raster layout and model choice
still affect runtime.

## Map-layer loading after panning and zooming

Authored vector overlays are culled, simplified and tessellated on a cancellable
worker. Unchanged views reuse the prepared meshes; changes to the camera, source
geometry or styling invalidate that snapshot. Very dense views limit display to
50,000 line segments and 1,000 point markers and show a zoom-in notice. These
display limits do not change the project geometry or GIS exports.

The Network navigator only formats visible rows. Node-editor aiming choices are
sorted in the background and reused until the network changes. GIS export
captures shared data before its worker builds the export snapshot, and opening
an exported file performs filesystem checks outside the UI thread. Link-result
delivery applies at most eight queued calculation messages per frame, with
at most 128 links in each link-result message.

Tile Manager refreshes its status and merged inventory on a worker at most twice
per second. Automatic land-cover prefetch also plans its tile intersections on
a worker, with one such prefetch batch active at a time.

Terrain, land cover and cached LiDAR have independent CPU rendering pools. Each
pool uses `(available logical processors - 1) / 3` workers, clamped to 1–16.
On the tested 32-processor machine this gives ten workers per layer. Jobs remain
bounded until their replies are accepted, and each layer accepts at most four
texture uploads per frame. Basemap downloads keep their existing concurrency.

Terrain rendering captures configuration and decoded local DEMs once per tile,
avoiding shared configuration and raster-store locks for every sampled pixel.
Source priority, NoData handling and vertical-offset arithmetic are preserved.
Recent sampled tile colors survive panning and zooming within the existing
16 MiB budget per layer; offscreen colors are evicted first. Returning to retained
tiles recolors them without sampling again. Source/style changes still invalidate
content, and viewport changes still cancel obsolete jobs. See [Map views](map-views.md).

The **2026-10-13 release-build** probe used 36 adjacent zoom-15 tiles, a
synthetic decoded local DEM, land-cover data, and five warm trials per worker
count. Medians on this computer were:

| Scope | Original two-worker path | Updated ten-worker path |
| --- | ---: | ---: |
| CPU sampling, water mask, shading and recoloring of 36 tiles | 212.6 ms | 15.0 ms |
| Headless viewport fill at 60 Hz, including admission and CPU texture creation | 306.3 ms | 153.0 ms |

Capturing source data once reduced the two-worker CPU time to 61.7 ms. The
updated renderer took 31.2 ms with four workers, 18.3 ms with eight, 12.0 ms with
16, and 13.6 ms with 32. The default divides CPU capacity among the three
overlays rather than assigning a full machine-sized pool to each one.

The approximately 14× CPU improvement is not a desktop loading-speed claim:
the headless viewport improved by approximately 2×. These probes exclude
network downloads, disk decoding, native GPU upload/draw time and the live UI.
Other terrain providers, raster sizes and simultaneous overlays can behave
differently. The regression tests additionally verify recent-view reuse,
bounded memory, cancellation, opacity changes and changed water geometry.

Reproduce the manual probe with:

```bash
cargo test --release --lib map_render_worker_benchmark -- --ignored --nocapture
```

## Measured differences

The development computer has a Ryzen 9 9950X with 16 cores / 32 logical processors,
an NVIDIA RTX 4070 Ti, integrated AMD Radeon Graphics, and a WD_BLACK SN850X NVMe.
Both GPUs were exposed through Vulkan. Timings below are medians of five warm
trials after an initial observation or warmup. Smaller times are better.

### Fast Site Finder compute

This comparison evaluates the **same Fast approximation** on every device:
32 candidates, each with 360 rays and 64 terrain-profile points. The timed work
includes input packing, scheduling, propagation, GPU transfers and readback. It
excludes terrain/land-cover loading, origin sampling, candidate scoring, result
publication, adapter initialization and UI.

The CPU worker allowance configures the approximate CPU evaluator, including its
fallback pool. During successful execution, "GPU only" assigns no candidates to
CPU propagation; CPU still packs inputs, schedules work and manages transfers.
A device failure may retry propagation on CPU. The allowance is a limit, not a
claim that all those workers were busy.

| Execution | CPU worker allowance | Median time (ms) |
| --- | ---: | ---: |
| CPU only | 1 | 143.247 |
| CPU only | 4 | 38.193 |
| CPU only | 8 | 21.601 |
| CPU only, best measured CPU configuration | 16 | 16.245 |
| CPU only | 32 | 17.266 |
| NVIDIA GPU only | 32 | 2.946 |
| AMD GPU only | 32 | 11.898 |
| Both GPUs | 32 | 3.315 |
| CPU + NVIDIA | 32 | 3.021 |
| CPU + AMD | 32 | 7.956 |
| CPU + both GPUs | 32 | 3.480 |

For this fixture, CPU + both GPUs completed compute **4.7 times faster** than the
best CPU-only configuration (16.245 / 3.480). NVIDIA alone was fastest, about
**5.5 times faster** than that CPU baseline. All 175 measured trials across 35
configurations had zero GPU-to-CPU fallback; the maximum CPU/GPU loss difference
was below 0.0001 dB, where dB is the decibel unit used for radio loss.

These are compute-stage results, **not measured whole-scan speedups**. If loading
and scoring take most of a real scan, faster propagation improves only the
remaining portion. This also does not compare Fast with full CPU ITM: those use
different propagation models. See the [Fast compute benchmark](site-finder-fast-benchmark.md).

### Complete LiDAR compilation experiment

Each trial builds six 1024×1024 surfaces with a 32-worker CPU allowance. Times
include native compressed-point decoding, coordinate projection, raster
finishing, required CPU evidence work, cache encoding/writes, manifest
publication, reload and index insertion. Downloads and application-wide surface
planning are excluded. Sparse and dense fixtures contain different numbers of
returns per cell.

| Execution | Concurrent build queues | Sparse median (s) | Dense median (s) |
| --- | ---: | ---: | ---: |
| CPU only | 1 | 0.689 | 2.411 |
| CPU only | 2 | 0.426 | 1.695 |
| CPU only | 3 | 0.350 | 1.104 |
| CPU + NVIDIA | 2 | 0.483 | 1.766 |
| CPU + AMD | 2 | 0.469 | 1.747 |
| CPU + both GPUs | 3 | 0.363 | 1.176 |

Three CPU queues reduced median elapsed time by **18% for sparse surfaces and
35% for dense surfaces** compared with two. No tested GPU combination met the
conservative 15% improvement requirement against the strongest measured CPU-only
configuration at its worker allowance.

That experimental recommendation compares against the best CPU-only queue count,
including three queues. Production's automatic selection is narrower: CPU/GPU
calibration must have matching execution slots. These historical probes used
one or two production slots. Even with
two queues on both sides, the dense GPU combinations above were slower than
CPU only (1.766 / 1.747 seconds versus 1.695 seconds).

The three-queue result is a historical **experiment**, not a prediction for the
current scheduler. Production now sizes concurrency from CPU capacity and the
configured RAM allowance. Some larger experimental combinations were
unavailable because they exceeded the benchmark's scratch limit. See the
[complete qualification report](mixed-device-qualification.md).

## Why low utilization can accompany a long wait

A surface build has several stages with different resource needs. Reading and
decompressing points, projecting coordinates, filling rasters, transferring GPU
buffers, encoding files and publishing results do not all run simultaneously.
Speeding up one stage helps only its share of elapsed time.

CPU utilization is usually averaged over logical processors. One fully occupied
logical processor on a 32-processor machine accounts for roughly 3% overall;
serialized decoding can therefore be busy while the total looks low. The dense
LiDAR experiment used about 1.0, 2.0 and 2.7 CPU-time equivalents with one, two
and three build queues despite allowing 32 workers. This is process CPU seconds
divided by elapsed seconds: 1.0 corresponds to one continuously busy logical
processor, not a count of physical cores. Decode/reprojection averaged about
0.41 seconds per dense build; adding workers within a build did not remove that
serialized stage.

A GPU utilization number also needs its engine and time interval. Rendering,
compute, transfers and CPU-only periods can appear in different counters. A
30% GPU reading alone cannot identify the stage delaying surface preparation.
The useful comparison is completed, verified work per elapsed second.

### Can NVMe still be the limiter?

Yes, particularly with cold files, many small files, snapshots, writes or
competing activity. A fast drive does not eliminate file-system overhead or CPU
decompression, and memory limits can prevent enough concurrent work to saturate
the drive.

The measured warm LiDAR fixtures did **not** show queue buildup on the monitored
NVMe.
Dense cohorts reported about 39 MiB of process read traffic, but the largest
sampled physical NVMe read rate was below 4 KiB/s because the operating system
served most reads from memory. Windows' average disk queue-length counter counts
outstanding requests averaged over each one-second sampling interval. For the
dense run, those samples averaged 0.0045 requests and the highest sample was
0.0072; fractional values mean the disk had no outstanding requests for most of
the interval, rather than a queue of fractional requests at an instant. Average
transfer latency was about 61 microseconds. These warm results do not establish
cold-survey performance. Process I/O counters also include device traffic and
cannot be treated as physical disk reads.

## Optimizations in the application

The mechanisms below are implemented. The tables above quantify only their
stated benchmark scopes; the other benefits have no whole-workflow speedup
measurement recorded here.

### Reuse results before starting expensive preparation

Persistent per-node Coverage grids let unchanged nodes reuse previous
calculations, including across application restarts. Each node's grid resolution
depends on that node rather than the selected group, so adding a distant node
does not invalidate every existing grid. Cache checks precede expensive terrain
and LiDAR preparation. Persistent network-link results similarly avoid repeating
unchanged link evaluations.

Reuse requires matching radio/model inputs and source identity. Surface changes
invalidate incompatible results. If Coverage used land-cover categories in place
of requested measured LiDAR, a later calculation must retry LiDAR rather than
treat that fallback as permanent. This reduces both compute and disk work while
preserving the meaning of a cached prediction. See
[data sources and caches](data-sources-and-caches.md).

### Share decoded rasters and freeze each calculation's inputs

Site Finder retains the managed terrain and land-cover decoded caches instead
of creating another full working set for each scan. Scans pin an immutable,
lock-free rectangular terrain view (`prepare_bounds`) covering the candidate and
target footprint within the 64 MiB pin budget — falling back to smaller batch or
candidate pins, or per-thread `CachedWorkerTerrainSampler` instances, without
taking global configuration locks per sample. When land-cover clutter or canopy
origin sampling is enabled, spans up to 100 1°×1° cells also capture an
immutable `LoadedLandCoverSnapshot`. Refinement retains the scan's captured
source and radio assumptions. Shared surface contexts also retain the prepared
rasters needed by their calculation, with memory accounting that counts shared
buffers once.

This avoids repeated decompression and allocation and reduces disk reads. It
also keeps settings changes from silently changing an existing scan's radio and
source configuration. Site Finder captures its water geometry and existing
coverage baseline: water polygons arriving afterward affect a new scan, rather
than rewriting the current scan or its refinement. These retained scan inputs
are separate from cache-validity checks for a new calculation. Decoded cache
misses and large data preparation still cost time and run on workers.

### Stream and overlap LiDAR builds within a memory budget

The native compiler streams bounded point batches and projects them on the
shared CPU pool. Independent surface jobs, EPT tiles and COPC blocks can use the
available workers together. Eligible multi-chunk LAZ files also use parallel
decompression when its extra codec and point buffers fit; unsupported or
oversized layouts retain a serial compatibility path.

Concurrency follows the configured decoded-memory allowance, rather than a
fixed 2 GiB preparation ceiling. Automatic memory management sizes that allowance
from detected RAM and available headroom; a manual setting is respected.
Admission includes retained rasters, encoded points, codec buffers, finishing
scratch and output encoding. A large job or a small allowance can still reduce
concurrency to one slot.

All CPU stages share the same worker pool. A worker allowance is a capacity,
not a promise that every core stays busy: a short final batch, serial file I/O,
ordered publication, provider waits and memory pressure can leave workers idle.
Provider connection and rate limits remain independent of CPU workers. Changed
execution semantics invalidate old LiDAR calibration; wider jobs need matching
new evidence before GPU finishing or calibrated timing estimates are selected.

The **2026-11-13 release-build smoke check** prepared 100 local corridor products
at distinct grid spacings, using the same small source throughout. Each case
rebuilt and published its outputs. One observation per configuration gave:

| CPU workers | Maximum concurrent jobs observed | Elapsed time |
| ---: | ---: | ---: |
| 1 | 1 | 1.737 s |
| 2 | 2 | 1.199 s |
| 32 | 32 | 0.650 s |

All configurations produced identical decoded surface payload hashes. A final
reopen reused all 100 products without rebuilding. Automatic memory admission
allowed approximately 18.7 GiB on this computer; this was a limit, not measured
RAM consumption. The source was repeatedly reused and the OS file cache was not
flushed. This single-run fixture check verifies wider dispatch and output
equivalence; it does not qualify throughput for dense surveys, cold storage,
network acquisition or the live desktop.

Reproduce it with:

```bash
cargo test --release --lib real_lidar_hundred_request_preparation_reuses_after_restart -- --ignored --nocapture --test-threads=1
```

The report is written to
`.feature-work/lidar-cpu-scaling-2026-11-13/hundred-request-preparation.json`.

### Accelerate LiDAR finishing without discarding evidence

The GPU compiler accelerates numeric raster finishing, including surface/ground
filling and bounded interpolation. Point decoding and coordinate projection
remain CPU work. GPU upload/readback, cache compression and publication remain
part of the complete job.

CPU replay repeats the filling/interpolation decisions on the already decoded
rasters. It reconstructs which neighboring cells support each filled cell,
support distances, missing-data masks and reference elevations; it does not
decode the point cloud again. GPU heights alone do not preserve the distinction
between measured returns and inferred ground: an interpolated gap must not
become observed ground and bypass the chosen ground-evidence policy. GPU results
must preserve missing-data masks and stay within the compiler's qualified 1 mm
elevation tolerance. Encoded obstacle heights used for clutter must also remain
consistent. Failed or unsupported device work falls back to CPU. On this machine
the finishing stage was too small to offset transfers and required CPU replay.

To supply calibration, open **Settings → Performance & Calibration…** from an
Advanced **Top Menu Bar** and press **Start benchmark** after other calculations
finish. The standard test includes CPU LiDAR preparation and compares GPU
preparation when an adapter is available. Successful records feed automatic
selection for matching production builds. The benchmark details show measured
scopes and unavailable work, and LiDAR build progress identifies the active
backend and stage when available.

Automatic GPU use requires a qualifying CPU baseline and at least five
matching complete paired trials. The fastest matching warm CPU time divided by
the slowest GPU time in those trials must be at least 1.15. Hardware, build,
worker allowance, grid, return density, execution slots and storage scope must
match. RidgeCast checks these scopes automatically: build
means executable identity; grid includes dimensions and cell spacing; return
density uses supported sparse/dense classes based on accepted return counts.
The desktop benchmark uses one isolated sparse 1024 × 1024 tile at 0.9144 m
spacing with the captured CPU worker allowance capped at 64. Other geometry,
batch sizes and density classes require matching measurements.
Unmatched or noisy measurements keep CPU execution.
This allows a different CPU/GPU ratio to produce a different decision without
assuming the development computer's result applies everywhere.

### Keep Full quality and Fast Site Finder separate

**Full quality (CPU)** evaluates the captured propagation model, including full
ITM when selected, processing 16-candidate chunks (64 in **Target points**) with
nested `(candidate, ray)` Rayon parallelism so small batches and refinement passes
keep CPU workers busy without per-candidate barriers. When radios are
omnidirectional, Fast, Full CPU, and Target points skip per-sample bearing and
vertical elevation-angle trigonometry. With **Require minimum fade margin** active
on compatible Target points scans, an exact free-space ceiling gate (`1.0 dB`
tolerance) prunes impossible candidates before profile sampling and orders
surviving targets hardest-first so failing candidates bail early. **Fast (CPU +
GPUs)** uses a separate versioned approximation: free-space loss, up to three
knife-edge diffraction contributions and a two-ray loss floor. CPU workers and
GPUs run matching Fast arithmetic. A Fast scan never mixes full ITM scores with
approximate scores, and choosing Fast does not change the Full quality evaluator.

Fast has a shared CPU worker pool and an independent queue for each cached,
distinct GPU exposed by the selected compute backend (invalidating the adapter
cache if a device fails). Discovery prefers Vulkan and avoids counting the same
physical card through several APIs. CPU and GPU batch sizes are respectively 1
and 8 candidates below 64, or 8 and 32 at 64 or more when GPUs are available;
CPU-only scans use batches of up to 16. GPU lanes prepare the next batch ahead of
execution when the scan has at least twice the GPU batch size in candidates. Each queue claims more
work dynamically from a shared atomic counter, which adapts allocation to device
throughput without assuming a fixed CPU/GPU ratio.

Completed batches publish promptly; final tie ordering remains stable. Near
quality-grade boundaries, the matching CPU approximation resolves tiny GPU
rounding differences. Device failures retry the same sampled batch on CPU using
the same approximation. Unsupported Fast settings leave Full quality available.

Dynamic allocation cannot remove the last slow batch already claimed by a
device. The 32-candidate benchmark therefore favored the discrete GPU alone;
using every CPU core and GPU does not guarantee the shortest elapsed time.
Production Fast currently uses CPU plus available GPUs; automatic selection of
the best device combination still needs wider and whole-scan benchmarks. See
[Site Finder choices and limitations](../how-to/find-and-validate-a-site.md).

### Keep progress and interactive ranking off the critical UI path

Site Finder publishes immutable chunks of results through a mailbox retaining
the latest update, avoiding a growing backlog when workers outpace display.
The UI receives shared chunk handles rather than copying every candidate row.
Neighborhood/Jealousy changes recompute ranking from retained base scores on
workers, without repeating propagation. Superseded jobs check cancellation and
discard obsolete publications.

These changes improve responsiveness and avoid wasted work; they are not
additional measured propagation speedups.

### Calibrate complete workloads and explain benchmark blockers

An Advanced **Top Menu Bar** provides **Settings → Performance & Calibration…**
and **Tools → Benchmark this computer…**. The Advanced **Coverage Panel** has
**Benchmark…** in the estimate row, and the open Site Finder window has
**Benchmark this computer…** in its footer. Active link, Coverage or Site Finder
calculations block calibration; the dialog names the blocker and offers enabled
navigation to its progress. This avoids timing competing application work while
leaving the user a useful action.

One desktop run measures propagation and LiDAR stages in about a minute and
reports representative Coverage, Site Finder and LiDAR preparation times.
LiDAR preparation includes cache writes, reload and publication. The separate
`lidar_surface_bench` developer example explores more fixture classes, worker
counts and storage diagnostics. Hardware, build and workload keys scope
each calibration. Fast mixed-device whole-scan estimates use their own
approximation. See
[benchmark this computer](../how-to/benchmark-this-computer.md).

## Calibration file and selection rules (for maintainers)

Source: `crates/ridgecast-engine/src/performance.rs`, `crates/ridgecast-engine/src/performance/lidar.rs`.

### `performance-calibration.json`

Saved benchmark results live in `performance-calibration.json` in the per-user
configuration directory, written atomically. It is a version 1 envelope around
two lists:

- `measurements` - propagation calibrations, one per (machine, backend, work
  family, fixture version, propagation settings). A work family is Coverage ·
  Vertex Grid, Coverage · Radial Sweep, or Site Finder (complete 360-ray,
  64-point candidates). Coverage units and Site Finder candidates are never
  interchangeable.
- `lidar_measurements` - LiDAR probes (below).

Limits: the file must be 1 MiB or smaller, with at most 128 propagation
measurements and 64 LiDAR probes; a larger or newer-version file is rejected with
an error and the app keeps working without calibration. When saving would exceed
1 MiB, the oldest measurement of either kind is dropped until it fits.

On load, the active snapshot includes compatible records for this machine and
build. Identity includes the computer name, CPU identifier, logical processor
count, version, git hash, OS, architecture, debug/release and a SHA-256 of the
executable. Other records remain in the bounded archive. LiDAR probes without a
storage identity apply only to the session that measured them.

A propagation record is trusted only if it passes strict checks, because the
file is user-editable: the fixture version matches (currently 2); it contains
exactly the three fixed probes for its family (3 km at 50 m grids, 5 km at 100 m,
10 km at 200 m; Site Finder probes have the ranges but no grid); each probe and
the total ran for at least 0.1 s with finite, positive, plausible rates (at most
10^12 units/s); the totals equal the sums of the probes; and the stored
range/grid envelope equals the probes'. A record that fails is ignored, not
repaired.

The standard desktop run shares a roughly one-minute budget across setup and
measurement stages. A batch already in progress can extend the elapsed time.

### LiDAR probes and CPU/GPU selection

A probe is one measured workload class: grid side (256, 1024 or 2048 cells),
spacing, sparse or dense returns, cohort of 1 or 6 jobs, one or two pipeline
slots, worker count (1 to 64), GPU adapter name, storage identity, warm or
first-use, compiler version (currently 2) and fixture version (currently 3). It
holds up to 15 trials; each must have been correctness-verified against the CPU
reference and have finite, positive times. The desktop benchmark targets five
warm trials within its time budget. The developer example's Quick and Extended
modes target five and seven warm trials per probe, respectively.

`select_lidar_execution` is deliberately conservative and uses no vendor or
utilisation heuristic:

1. Only probes that are valid, from this exact machine and build, measured with
   a worker count no larger than the current allowance, and matching the work's
   side, spacing, density class, cohort size (6 when six or more jobs remain,
   else 1), pipeline slots and storage identity are considered. Unknown density
   gives CPU and the reason `UnknownWork`.
2. The **CPU choice** needs at least **5 warm trials**, and a probe measured at
   the current worker allowance must exist; among qualifying probes the one with
   the lowest median CPU time sets the worker count and the time estimate
   (median, minimum and maximum scaled by the remaining jobs per cohort). Without
   it, the decision is `InsufficientEvidence` and the allowance is used.
3. The **GPU choice** also needs the work's adapter to match, the probe's warm
   state to match whether the device is ready, at least 5 trials that all have a
   GPU time, and **fastest CPU time over slowest GPU time of at least 1.15**.
   The fastest CPU time is taken from every matching warm probe,
   even one with fewer than 5 trials, so partial observations can veto a GPU
   gain. If several GPU probes qualify, the one with the lowest median GPU time
   wins. No adapter gives `DeviceUnavailable`.
4. **At run time** a batch's GPU use is suspended for the rest of the batch on
   any GPU failure or fallback, or once the median of the last 5 GPU completions
   is slower than the slowest qualifying CPU trial. Runtime observations never
   become calibration.

### Mixed-device diagnostics

`benchmark_mixed` (`crates/ridgecast-engine/src/performance/lidar/mixed.rs`) runs separate experiment
cohorts, never used for selection: CPU-only at 1 to N slots, each adapter paired
with a CPU lane, and, with two or more adapters, every device together. Inputs
are bounded: grid side 256, 1024 or 2048; 1 to 128 jobs, more than the number of
adapters; 5 to 15 warm trials; 1 to 64 workers. Lane `n` starts with job `n`
and later jobs are taken from a shared counter, so faster lanes do more work.
Each record has one first-use observation plus the warm trials, per-lane job
timings, process counters, and an `unavailable_reason` when it could not run;
a failing scenario marks only its own record. The report states the host
memory limit, the aggregate device limit and scratch limit it ran under. Host
memory for builds is divided evenly across lanes.

## Further work

The measurements support testing wider CPU build-slot counts and parallel
decode/reprojection before investing further in LiDAR GPU finishing. Those tests
need representative cached surveys, cold-file measurements, memory admission
and a shared CPU budget across builds and inner loops.

For Fast Site Finder, the next measurements should vary candidate counts, batch
sizes, worker allowances and CPU/GPU combinations, and include preparation and
scoring. A full-quality GPU propagation backend would require implementing and
validating the complete model independently. Current GPU knife-edge diffraction
does not provide full ITM. CPU Full quality preserves the selected complete
propagation model; these performance measurements do not establish either
mode's real-world prediction accuracy.


## Interactive preview and viewshed

Set `RIDGECAST_BENCH=1` and run
`cargo test --workspace --lib --locked -- --nocapture fused_preview_differential viewshed_gpu_matches`.
One debug run on a GeForce RTX 4070 Ti (Vulkan 610.88) measured the following
warm compute times with inputs already sampled. These exclude file access,
terrain preparation, rendering and any subsequent CPU ridge refinement.

| Fixture | CPU | Previous GPU | New GPU |
| --- | ---: | ---: | ---: |
| 15,360 directional rings, clear, median of nine | 1.678 ms | 0.620 ms (separate dispatches) | 0.461 ms |
| 66,049 viewshed cells | 4.883 ms | CPU only | 2.530 ms |

Packing the original horizontal and vertical cuts for both endpoints into
one texture lets the propagation dispatch interpolate measured gain. The
maximum difference from the matching CPU approximation was 0.000041 dB
(p95 at most 0.000028 dB) over flat, single-ridge, multiple-ridge, clutter
and directional fixtures of 60 samples each. Against full CPU propagation,
unrefined ridge errors reached 37.35 dB. After CPU refinement the largest
maximum and p95 across fixtures were 0.814 and 0.540 dB rounded up.
Viewshed classifications agreed including missing cells. Expect smaller
speedups or slower previews where many obstructed paths require CPU work.

## Planning and radio benchmarks

For a repeatable debug comparison set `RIDGECAST_BENCH=1` and run
`cargo test --workspace --lib --locked -- --nocapture --test-threads=1 portfolio:: carrier_overhead_on_matched_sites`.
The first row includes terrain sampling and directional link budgets. The
second isolates search using synthetic masks with nonuniform weights.
Both permit up to five additions. The repeat column includes verification
after a pin and ban on the same matrix.

| Configurations × targets | Preparation | Search | Verification | Repeat |
| --- | ---: | ---: | ---: | ---: |
| 100 × 2,000 offline terrain | 1,145.8 ms | 29.9 ms | 1.5 ms | 24.8 ms |
| 500 × 15,000 weighted masks | Prebuilt | 419.1 ms | 6.2 ms | 301.9 ms |

Scoring only the new coverage and new backup in each proposed bundle
cut the larger fixture's search from 832.4 ms. The previous repeat took
736.8 ms. These numbers describe these fixtures. Large inventories with
multiple configurations, dense relay graphs or higher site budgets can
take longer, particularly during terrain preparation.

The Urban LoRa timing case tunes all six radios to one carrier, switching
between implicit legacy nodes and an explicitly grouped pair and channel
assignments at identical positions. Both produced ten two-way pairs and
851 covered cells. Medians over ten alternating runs after two warmups
include worker startup. Each first run used a fresh session and coverage
cache with resident source rasters.

| Profile representation | First links | First coverage | Repeat links | Repeat coverage |
| --- | ---: | ---: | ---: | ---: |
| Implicit | 112.95 ms | 29.82 ms | 62.72 ms | 4.77 ms |
| Explicit | 118.36 ms | 28.56 ms | 56.20 ms | 5.05 ms |

First link time increased by 4.8% on this run. The direction reversed on
repeat. The small differences include scheduling and cache variability.

## Offline desktop journeys

Run `cargo test -p ridgecast --lib --locked offline_desktop_journeys -- --nocapture`.
The harness creates a clean temporary workspace for each window size.
It exercises 44 steps at each size, including the real application logic,
layout, pointer and keyboard events, worker results and error dialogs.
It uses fixture paths for native pickers, checks the offline invitation
form without contacting a server and constructs the 3D scene without
submitting frames to a display.

| Window | Frames | Median | 95th percentile | Slowest |
| --- | ---: | ---: | ---: | ---: |
| 1024 × 768 | 686 | 2.68 ms | 8.56 ms | 45.12 ms |
| 1920 × 1080 | 664 | 3.85 ms | 9.81 ms | 62.66 ms |

These debug measurements include egui shape collection. The number of
frames varies with worker completion. The stall guard is deliberately
loose for shared CI machines. Check swapchain presentation, native file
dialogs and actual input latency on the intended desktop separately.

## Traffic simulation scale check

Run the offline comparison from the repository root. The second command
also runs two opt-in measurements. It uses the desktop test harness for
the frame sample and the engine's offline terrain fixture for preparation.

```sh
cargo test -p ridgecast-engine --locked simulation_indexed_oracle
cargo test --workspace --lib --locked -- --ignored --nocapture --test-threads=1 simulation_desktop_scale_matrix simulation_terrain_preparation
```

The indexed worker groups matching radio profiles for coupling and advances
through local arrivals in time order. Signals outside the current half-open
interval contribute exactly zero power. All overlapping signals enter the same
transmitter-ID-ordered calculation as the exhaustive worker, including weak
interferers, incompatible traffic and uncertain bounds. The worker can fall
back to rebuilding the slice if the index cannot fit or an arrival would end
inside the window. Independent seeds can run two at a time when each trial's
memory allowance is at most 128 MiB and two workers are available. Larger
allowances keep the trials serial. Limits and the order of reported pairs
stay unchanged.

### Synthetic measurements on 2026-12-12

Windows build 26300, AMD Ryzen 9 9950X (16 cores, 32 logical processors),
unoptimized Rust test profile on a shared development machine. Each run uses
two simulated seconds, 8-byte MeshCore group payloads, one designated listener
and 300 m paths at −100 dBm. Quiet sends five messages from one companion
400 ms apart. Burst starts all other radios together once. Saturated queues
eight such bursts 10 ms apart. Every report was compared with the exhaustive
result before timing. A 500-radio manifest was rejected during validation
in 15.5 µs, before building paths. The 64-radio ceiling remains in place.

- **Speed** is simulated seconds per wall second from the middle sorted time
  of at least three indexed runs per case. It includes synthetic path setup
  and report generation after manifest validation. Compare repeated runs
  before inferring any timing effect from tracing.
- **Peak bytes** is the worker budget high-water mark, including conservative
  map and scratch reservations and overlapping buffers during growth. This
  excludes shared inputs, allocator overhead, global caches and UI memory.
  It does not measure process resident memory.
- **Frame** is p95 over at least 40 headless egui frames while the worker
  runs. These measurements used the earlier 840 × 1300 point panel with
  a four-radio example running. They predate the project traffic panel
  and its terrain preparation. GPU presentation, the map and native input
  latency are outside this test.
- **Cancel** is p95 over 20 in-flight cancellations per case, from requesting
  cancellation to the return of `simulate_indexed`. The timer stops before
  report cleanup and thread teardown. The harness requests cancellation as
  the clock begins integrating after the first access boundary. The proposed
  event-loop target is **250 ms p95**, separate from preparation. The warm offline
  five-radio terrain build took 6.2447 ms (median of five). That fixture
  uses a flat 2 × 2 synthetic elevation tile with one radio outside coverage.
- **Trace** gives retained rows with a 16,384-row cap. A dash means tracing
  was off. An asterisk indicates truncated detail. Event counts cover the
  complete run in every row.

| Radios | Traffic | Trace | Events | Speed | Peak bytes | Frame (ms) | Cancel (ms) |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 8 | Quiet | — | 96 | 1028.81 | 355656 | 0.897 | 0.019 |
| 8 | Quiet | 255 | 96 | 1000.45 | 429288 | 0.801 | 0.013 |
| 8 | Burst | — | 85 | 1247.58 | 360920 | 0.788 | 0.014 |
| 8 | Burst | 168 | 85 | 1190.97 | 433752 | 0.945 | 0.016 |
| 8 | Saturated | — | 673 | 464.21 | 368280 | 0.769 | 0.018 |
| 8 | Saturated | 1687 | 673 | 380.87 | 957112 | 0.896 | 0.019 |
| 32 | Quiet | — | 336 | 140.21 | 2072456 | 0.765 | 0.123 |
| 32 | Quiet | 1095 | 336 | 137.38 | 2661224 | 0.767 | 0.153 |
| 32 | Burst | — | 1117 | 125.61 | 2139608 | 0.914 | 0.141 |
| 32 | Burst | 2976 | 1117 | 90.00 | 3302360 | 0.839 | 0.212 |
| 32 | Saturated | — | 8929 | 37.85 | 2225464 | 0.927 | 0.243 |
| 32 | Saturated | 16384\* | 8929 | 22.85 | 6903096 | 0.835 | 0.209 |
| 64 | Quiet | — | 656 | 43.09 | 6427016 | 0.911 | 0.509 |
| 64 | Quiet | 2215 | 656 | 42.89 | 7604328 | 0.749 | 0.838 |
| 64 | Burst | — | 4285 | 33.31 | 6684888 | 0.783 | 0.693 |
| 64 | Burst | 12096 | 4285 | 20.06 | 11328728 | 0.806 | 0.938 |
| 64 | Saturated | — | 34273 | 8.82 | 6980152 | 0.944 | 0.750 |
| 64 | Saturated | 16384\* | 34273 | 6.94 | 11534904 | 0.901 | 0.805 |
