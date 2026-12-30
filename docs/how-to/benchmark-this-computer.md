# Benchmark this computer

Switch to **Advanced** at the right end of the menu bar to find the benchmark.
In **Custom**, visibility follows the surface you use.

- **Settings → Performance & Calibration…** or **Tools → Benchmark this computer…** with an Advanced **Top Menu Bar**.
- **Benchmark…** in the estimate row of the Advanced **Coverage Panel**, when the estimate row is displayed.
- **Benchmark this computer…** at the bottom of Site Finder. Open Site Finder from **Analysis → Planning → Site Finder** with an Advanced **Top Menu Bar**.

## Run the benchmark

Press **Start benchmark** when other calculations finish. The standard test
takes about a minute and uses generated terrain and point clouds, so it works
offline. RidgeCast measures CPU work and automatically includes supported GPU
work when an adapter is ready. Setup and the final batch can affect elapsed
time.

If network links, amateur candidate links, Coverage or Site Finder are busy,
the window names the work and offers **Show calculation progress** or
**Show Site Finder**. Closing the benchmark window leaves the test running.
**Cancel benchmark** keeps the previous successful calibration. New network
link requests cancel a running benchmark, and amateur candidate links wait for
it to finish.

## Read the results

The summary shows three times. Lower times mean faster work on the benchmark
fixture.

- **Coverage map (5 km, 100 m grid)** shows the average compute time for one Vertex Grid coverage area.
- **Site Finder candidate (5 km)** shows the average CPU time to evaluate one candidate.
- **LiDAR tile (1024 × 1024)** shows the median warm CPU time to build one sparse surface on the cache volume used for the test.

Expand **Details** for other measured work, GPU results when
available, and the scope of each measurement. If LiDAR or GPU work is
unavailable, successful CPU propagation measurements can still be saved.
The Coverage and Site Finder scores use your current propagation settings.
With Complete P.1812 selected, the benchmark measures Coverage and leaves the
Site Finder time unavailable.

RidgeCast uses saved measurements to improve Coverage and Site Finder
calculation estimates. The benchmark confirms when those measurements reach
disk. The saved records are scoped to the hardware, executable and workload.
Propagation measurements also capture the active model settings. A change to
those inputs can make a new run necessary.

Coverage also measures CPU Radial Sweep. Its estimate row shows the expected
time for one fresh coverage calculation at the default evaluation radius, with
required geodata available. Full quality Site Finder uses a compatible CPU rate
when available. Fast Site Finder has its own mixed CPU and GPU approximation.
Other objectives, clutter or geometry outside the measured range can use a
rough baseline. Measured-surface Coverage can use a fallback estimate.
Downloads, cold caches and other software can add time. These measurements
estimate computation time and do not validate RF predictions.

## LiDAR preparation

The surface benchmark runs the production compiler with a generated compressed
point cloud. It includes decoding, surface and supporting data generation,
temporary cache writes, reload and validation. The temporary files live on the
active cache volume and use a separate scratch directory. An unknown volume
identity makes the measurements usable for the current session only.

A matching production build needs five complete warm trials for a calibrated
estimate. Automatic GPU selection also needs five complete matching CPU/GPU
pairs and a conservative speed advantage. RidgeCast keeps CPU execution for
unmatched or inconclusive measurements. The warm times reflect the measured
build and cache conditions. For qualification rules, see
[Performance and optimization](../reference/performance.md#lidar-probes-and-cpugpu-selection).

Return to [Site Finder](find-and-validate-a-site.md) or
[Coverage](generate-and-export-coverage.md) to use the estimates.
