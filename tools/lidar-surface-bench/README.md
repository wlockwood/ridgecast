# Production LiDAR benchmark

Run from the repository with an active cache directory on the filesystem being
measured. No downloads or developer dataset are required. The tool generates
compressed LAS/LAZ inputs, uses the production native reader and CPU/GPU compiler,
uses the shared production obstruction, decimated-ground, density and support
writer, manifest serialization, atomic publication, reload and isolated cache
index insertion. Known observed cells and roofs are checked before parity;
empty output cannot qualify a GPU. Exact missing masks, support and diagnostic
planes must match, with at most 1 mm elevation error.

```powershell
pwsh -File tools/lidar-surface-bench/run.ps1 -CacheDirectory D:/geodata/cache -CpuOnly -Workers 4
pwsh -File tools/lidar-surface-bench/run.ps1 -CacheDirectory D:/geodata/cache -Adapter NVIDIA -Workers 16 -Extended
pwsh -File tools/lidar-surface-bench/run.ps1 -ChecksOnly -Adapter 'AMD Radeon'
```

The Cargo example also accepts a smaller budget for smoke checks:

```powershell
cargo run --release --example lidar_surface_bench -- --cache-directory D:/geodata/cache --gpu --adapter NVIDIA --workers 8 --extended
```

Use worker allowances 1, 4, 8 and 16 to compare CPU/GPU ratios. Quick targets
30 seconds; Extended targets 120 measured seconds. Fixture generation, CPU
references, storage diagnostics and first-use warmups are outside that budget;
allow setup and admitted jobs to finish.
Results distinguish first use from warm runs and report unavailable classes
when the budget or hardware cannot supply five complete paired trials. The
actual one/two-slot scheduler class is recorded. GPU qualification needs the
fastest CPU / slowest GPU full-path ratio to reach 1.15; lower worker counts must
not stand in for an unmeasured full CPU allowance.

Reports include all raw wall times, CPU/GPU stages, adapter/driver, executable,
fixture checksum/version, worker count, volume identity and storage evidence.
JSON goes to `.feature-work/lidar-gpu-bench/`; progress goes to stderr. The CLI
does not write desktop calibration. Its executable fingerprint differs from
the desktop, so run **Performance & Calibration** for application routing.

Scratch files stay below 256 MiB on the supplied filesystem, and their temporary
directory is removed on exit. Reopen cache state is warm or unknown; no OS cache
flush, physical cold-disk test or NVMe saturation claim is made. Writes follow
buffered production semantics. Zstd-3/9 diagnostics include elevation and support
bytes and verify the existing envelope; they do not alter compression policy.

`bench.rs` and `surface.wgsl` retain the earlier numeric feasibility experiment.
They are historical evidence: this runner now calls the production engine.
The earlier numeric 2.15× result is not a full-application speedup claim.

## Development-machine qualification, 2026-10-07

Implementation `7a98461b`, compiler revision 1, fixture revision 3. Both NVIDIA
and AMD adapters passed 11 release compiler tests and the full-artifact
publication/reload test. CPU-only Quick, both adapters' Extended runs, and
NVIDIA Quick runs with worker allowances 1/4/8/16 completed successfully.
Reports retain all trials and explicitly identify classes that did not obtain
five paired samples within their budget.

The table shows complete wall-time ranges for six sparse builds with two
admitted slots; compare only rows with the same grid and allowance.

| Grid | CPU allowance | Adapter | CPU seconds | Hybrid seconds | Paired trials |
| --- | ---: | --- | ---: | ---: | ---: |
| 2048 | 32 | NVIDIA | 1.340–1.508 | 1.946–2.198 | 7 |
| 2048 | 32 | AMD | 1.315–1.398 | 1.937–2.002 | 7 |
| 1024 | 1 | NVIDIA | 1.264–1.334 | 1.179–1.253 | 5 |
| 1024 | 4 | NVIDIA | 0.623–0.680 | 0.765–0.826 | 5 |
| 1024 | 8 | NVIDIA | 0.497–0.512 | 0.536–0.669 | 5 |
| 1024 | 16 | NVIDIA | 0.412–0.470 | 0.495–0.583 | 5 |

No measured candidate cleared the conservative 15% gate against the strongest
CPU configuration available within its captured allowance. Auto therefore
retains CPU for these classes. The one-worker improvement was insufficient;
this is not a recommendation for other hardware or unmeasured classes.

A separate real-preparation 100-request fixture published identical outputs
in serial CPU, pipelined CPU and Auto modes: 1.502 s, 1.053 s and 1.065 s,
respectively. Restart reused all 100 with zero builds. This single small-fixture
run suggests a pipeline benefit, not a representative application speedup.

Raw reports and review evidence stay machine-local under
`.feature-work/lidar-gpu-bench/`: `production-v3-*.json`, matching progress/test
logs, `production-v3-summary.json`, and the original/current 100-request
reports. Fixture-1/2 reports and the earlier numeric prototype are diagnostic
only and cannot qualify the current compiler.
