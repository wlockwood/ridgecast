# Benchmark this computer

Switch to **Advanced** at the right end of the menu bar to see all three
benchmark entry points. In **Custom**, their visibility follows the surface you
use.

- **Settings → Performance & Calibration…** or **Tools → Benchmark this
  computer…** with an Advanced **Top Menu Bar**.
- **Benchmark…** in the estimate row of the Advanced **Coverage Panel**, when
  the estimate row is displayed.
- **Benchmark this computer…** in the footer of the Site Finder window. Open
  Site Finder from **Analysis → Planning → Site Finder** with an Advanced
  **Top Menu Bar**.

The benchmark shares computation estimates between Coverage and Site Finder.
**Performance & Calibration** confirms when successful measurements are saved
to disk. A running benchmark continues after you close its window, Coverage or
Site Finder. RidgeCast keeps a bounded set of measurements across restarts and
reports when saved results belong to a different build or hardware setup. Older
results can be reused if you reopen the same executable on the same hardware.

Select **Propagation**, **LiDAR preparation**, or both, then choose **CPU**,
**GPU**, or both and **Quick · ~30s** or **Extended · ~2min**.
Finish other calculations first, then press **Start benchmark**.
The window names any running network link, amateur candidate link, Coverage or Site Finder calculation
that prevents benchmarking. **Show calculation progress** or **Show Site Finder**
opens its progress without closing the benchmark window. Start becomes available
when those calculations finish; **Cancel benchmark** appears only while a
benchmark is running. A completed Coverage run's additional-terrain offer does
not count as running computation, but its **Enable dataset `<name>` and try again** action waits until the
benchmark finishes or is canceled.

Workload families and backends run sequentially, with setup and warmup excluded
from measurement.
A selected family receives the whole budget; selecting both splits it between
them. Setup and an admitted batch can extend the approximate duration.
**Cancel benchmark** preserves the
previous successful calibration. Canceled/failed runs do not replace it. New
network link requests cancel calibration to avoid publishing results distorted
by competing application work. Amateur candidate links wait for a running
benchmark to finish. The benchmark's options stay fixed during its run.

Real engine jobs evaluate local synthetic hills, without terrain downloads.
CPU workloads include normal Vertex Grid and Radial Sweep Coverage and supported
Site Finder evaluation. GPU measures Site Finder's 360-ray/64-point workload on
the initialized adapter. Normal full Coverage remains a CPU workload. GPU requires
compatible settings. Complete P.1812 Coverage can be measured although its
Site Finder compatibility evaluator is unsupported.

Each workload measures **3, 5 and 10 km** ranges. Coverage pairs those with
**50, 100 and 200 m** grids; the radial fixture uses **10°** angular steps.
Saved records contain individual probes and a derived envelope. Rates pool
completed work units and measured time, excluding warmup. Work units differ by
family, so displayed rates are not direct speed comparisons. Batch spread is
observed variation, not a statistical confidence interval.

Benchmark calibration requires matching hardware, executable build, active
model settings, workload and supported geometry inside the measured scope.
Changes to link-only LiDAR corridors or inactive LiDAR settings don't invalidate
bare-earth estimates. Other objectives, clutter or extrapolated geometry can
use measured rates as a **rough baseline**. Coverage using measured surfaces
and workloads without matching calibration use fallback estimates.
Site Finder's Full quality CPU action uses its compatible CPU range even when
LiDAR surfaces are enabled for Coverage. Fast uses
a separate approximation across CPU workers and available GPUs; the existing
single-device calibration does not qualify that mixed workload.
Developers can compare the matching approximation using the offline
[Fast compute benchmark](../reference/site-finder-fast-benchmark.md), whose
results exclude terrain preparation and candidate scoring.
Coverage also retains estimates
learned from completed calculations. Downloads, cold caches, data preparation,
other software and cached-result reuse can change elapsed time.

## LiDAR preparation

Keep **CPU** selected for the comparison baseline. RidgeCast generates compressed
local point clouds with known ground and roof returns, then uses its production
compiler, cache writers and readers. No survey download or developer dataset is
needed. LiDAR GPU comparisons do not depend on the selected propagation model.

Measurements distinguish 256×256, 1024×1024 and 2048×2048 grids at 0.9144 m,
sparse/dense returns, isolated builds and six-build cohorts. Quick measures one
worker and the captured CPU allowance on classes that fit its budget. Extended
also tries 4, 8 and 16 workers, clipped to that allowance. The allowed count is
bounded by available CPU parallelism and 64. Large cohorts use the same bounded
production scheduler; the results state whether one or two slots were admitted.
Unmeasured combinations remain unavailable.

The CPU and GPU ranges include decoding, required CPU support work, transfers,
the actual obstruction and decimated-ground cache layout, density/support
encoding, manifest publication, reload and index insertion. First-use samples
are separate from warm samples. **Stages and storage details** shows the adapter,
volume scope, unavailable reasons and individual stages. Stages may overlap and
must not be added to complete wall time.

Automatic GPU selection needs a qualifying CPU baseline and at least five
matching complete paired trials. The fastest matching warm CPU time divided by
the slowest GPU time in those trials must be at least 1.15, corresponding to
about 13% lower GPU wall time at the threshold. Selection also requires matching
build, hardware, worker allowance, grid, return density, execution slots and
storage scope. A strong CPU or a smaller
GPU may therefore favor CPU. Missing, noisy or unmatched measurements stay CPU.
A first build with unknown return density uses the captured CPU allowance for
decoding. Its finishing step can use GPU after identifying the class if that
isolated scope qualifies. Matching later builds can also select a measured
worker count; unknown classes keep rough or absent estimates. GPU failures
visibly fall back to CPU; canceled work does not become calibration.

Storage diagnostics create at most 256 MiB of temporary files on the active cache
filesystem and remove their own scratch directory afterward. They compare memory
copies, large and many-small-file reads, buffered writes, and verified zstd-3/9
envelopes containing elevation and support samples. The test does not change the
production compression policy. Reopened reads are **warm** or **cache state
unknown**; the OS cache is not flushed. These are file API measurements and do
not prove physical NVMe saturation. Unknown volume identity makes storage-scoped
calibration usable only in the current session.

CPU identity, GPU adapter/driver identity, workload, settings and fixture version
scope saved calibration. Updating RidgeCast or changing those inputs can make
older records inapplicable. Run again for fresh measurements. Synthetic benchmark
results estimate computation time; they do not establish RF prediction accuracy.

Return to [Site Finder](find-and-validate-a-site.md) or
[Coverage](generate-and-export-coverage.md) to use the estimates.
