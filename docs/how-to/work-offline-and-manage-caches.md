# Work offline and manage cached data

### Take a shared network offline

Open the invitation while connected so RidgeCast can save a working file.
Hover the sync status below the map to note its path. Then turn on
**Settings → Work Offline**. To reopen the project offline, select the same
`.ridgecast-online` file with **File → Open Network…** and choose **Open
Working File**. See [Reopen the working file](share-an-online-network.md#reopen-the-working-file).

If you have edit access, RidgeCast saves completed edits to that file. Turn
off **Work Offline** when you can reach the host again. Wait for **Your edits uploaded**
below the map to confirm the edits reached it. Calculations use the terrain
and other data available in your local caches. Prepare those caches before
disconnecting if you plan to calculate coverage in the field.

## Prepare a specific calculation task

Switch to **Advanced** at the right end of the menu bar to reveal **Tools**. In
**Custom**, set **Top Menu Bar** to **Advanced**.

Open **Tools → Prepare Data for Offline Calculations…**. Choose the selected link (or pairs of
selected nodes), coverage, or Site Finder in the current viewport. Coverage uses
the same eligible radios and per-radio evaluation radii as the calculation.
Hidden and disabled sites and markers are skipped. Unique Coverage includes
the comparison radios. The request freezes the geometry, sampling resolution,
refinement and applicable source requirements. Set profile spacing for links
and add checks for any extra datasets you plan to use. Changing the network,
selection or request invalidates the older report.

**Check task from disk** runs on a worker and contacts no providers. Each selected
requirement is reported as **ready**, **missing**, **partial**, **unsupported**,
or **capped**. Valid sampled elevations/classes/population/surface heights are
counted separately from file inventory. NoData, corruption, a disabled source,
or an extent without source coverage cannot establish readiness. RF calculation
cache reuse is explicitly separate from source-data availability.

The probe cap is at most 50,000, selected link pairs at most 256, preparation at
most 512 terrain tiles and population preparation at most 16 country products.
An exceeded cap is never a ready result. Narrow the requested task or use a
coarser actual calculation setting before preparing it. Download estimates are
rough planning figures; country files and public measured surfaces have variable
size. A report describes the requested sampling, rather than certifying every
pixel in a rectangular region.

With downloads running, **Prepare selected requirements online** plans the
bounded requests, prepares missing data and rechecks it. **Cancel task work**
cancels that worker and its logical download tickets while unrelated downloads
continue. A transfer already inside an HTTP call stops at its next bounded
timeout/checkpoint. Normal download pause, cancel and offline controls also apply.
Public measured-surface preparation follows selected link corridors and at most
16 coverage or Site Finder probe locations. Larger missing surface requirements
are reported as capped. Registered surveys and disk-cached public surfaces are
also checked. A missing measured sample keeps categorical fallback, and this flow
never promises global LiDAR.

The optional basemap row reports the requested zoom range separately from RF
readiness. Inspect the map at the needed zooms while online and verify them
after switching offline. With **Exclude fully water** enabled, Site Finder's
check includes categorical land cover and explains the limit of the regional
vector water check. The scan uses available sources to classify water. Candidates
that cannot be classified as fully water remain eligible.

[Registered local rasters](register-local-raster-sources.md) are restored from
their checked content copies. Corrupt or replaced copies are reported and require
an explicit re-import. Recheck the task after changing sources or preparing more
data, then enable **Downloads → Work offline** and run the intended calculation.

## Prepare an area for offline work

Switch to **Advanced** at the right end of the menu bar. In **Custom**, set
**Layers Drawer** to **Advanced** for **Prepare Offline Area…**.

This dialog checks and downloads terrain and NLCD land-cover tiles. Use the
separate checks below for regional water, basemap imagery, LiDAR, population
and calculated results.

1. While online, open **Layers → Data preparation → Prepare Offline Area…**.
   Enter the west, east, south, and north coordinates in decimal degrees, or
   choose **Use Visible Map** to copy the current map extent. You can edit the
   coordinates afterward; panning the map does not change the selected region.
2. Choose **Check Availability**. RidgeCast checks local terrain and NLCD land-cover
   files in the background and reports missing tiles and any data source with
   no applicable tiles. The report describes a cache snapshot. Changing cache
   folders, clearing inspected caches, or changing sources requires a new
   check. If a count is capped, split the region into smaller parts.
3. Choose **Download Missing Tiles** while online if the completed check reports
   missing tiles and the counts are below the cap. Watch the remaining counts
   and the **Downloads** window for failures. Hover over a failure for details.
   **Retry supported failures** retries terrain and NLCD transfers from enabled
   sources. FCC, water, population, and LiDAR rows point back to their own
   controls. The area counts report file presence. Use the task checker
   above to validate sampled data and detect NoData. **Cancel Downloads** stops
   active downloads from all tasks.
4. Pan with the terrain overlay visible at the needed zooms while online to
   request regional water. Run the links and coverage you expect to use so their
   dependent data and persistent results are cached.
5. Open **Downloads** (click the status-bar downloads indicator at the bottom right) and wait for active transfers to finish.
6. Enable **Settings → Work Offline** (or **Work offline** inside **Downloads**).
7. Revisit the area and repeat the intended calculations, including any Site
   Finder scan that relies on water exclusion. With exclusion enabled, Site Finder
   removes footprints it can classify as fully water. Missing or incomplete water
   data can leave offshore candidates eligible. See [Water sources and mask
   provenance](../reference/water-mask-provenance.md).

**Work Offline** is also available in **Basic**. It blocks new data requests,
including basemap tiles, regional water, FCC refresh and Census geocoding.
Previously cached data remains available. An area that was never downloaded can
remain blank. A request already inside an HTTP call can finish, and supported
transfers pause at their next checkpoint. The **Downloads** window tracks
registered transfers. In-app update checks and downloads also require online
mode. Browser links open outside RidgeCast and follow the browser's settings.

## Move the cache to another disk

1. Switch to **Advanced** at the right end of the menu bar. In **Custom**, set
   **Top Menu Bar** to **Advanced**. Open **Settings → Terrain & Geodata Settings**.
2. Choose a new cache directory.
3. Select **Apply Cache Folder** beside the path. Switching cancels active
   downloads once the target cache and registered local sources are ready.
4. Confirm that the dialog reports the new active root and that new work uses it.
5. Check that registered DEMs, surveys, and WorldCover crops still supply data,
   then restart RidgeCast and recheck them. RidgeCast redirects new cache work
   and continues to use the recorded paths for registered rasters. Keep their
   backing files at those paths, or explicitly re-import them and verify the
   replacement registrations before moving or removing the old tree.

Keep the external originals and registration settings with your backups. A
[portable project bundle](../reference/files-and-formats.md#portable-project-bundles)
can include registered rasters within its size limits. Protect the old cache
while retaining it because it can reveal downloaded study areas and derived
results. Each RidgeCast installation needs its own writable cache root.

After moving to another volume, rerun **Settings → Performance & Calibration…**
with **LiDAR preparation** selected. Old filesystem measurements cannot qualify
the new volume. The benchmark works offline using local generated point clouds
and at most 256 MiB of temporary files; cancellation removes its scratch files
and retains prior calibration. Existing prepared surfaces keep their normal
freshness and reuse rules when the selected CPU/GPU backend changes. Read-cache
state is warm or unknown, rather than a claimed cold NVMe measurement. See
[Benchmark this computer](benchmark-this-computer.md#lidar-preparation).

## Reduce cache usage

Switch to **Advanced** at the right end of the menu bar. In **Custom**, set
**Top Menu Bar** to **Advanced**. The **Cache limits are disabled** warning also
offers **Open cache settings** directly.

For decoded terrain in RAM, open **Settings → Terrain & Geodata Settings →
Memory & Disk Budgets → Decoded Tile Memory**. **Automatic** adjusts a combined
terrain and prepared-surface allowance to physical RAM and current memory
availability. **Manual** uses your saved per-source budget. The automatic readout
includes link-worker caches and counts shared allocations once. Recently used
terrain and working sets retained by calculations may temporarily exceed either
allowance to avoid repeated decoding. This setting does not change disk limits.

Use **Settings → Terrain & Geodata Settings** (**Geodata Disk Cache**) to inspect
each category, edit limits, or use **Clear cache…**. **Compact** tests cached
terrain and LiDAR surface TIFFs for compression savings. Regional water under
`water_vector/` shares the **Map tiles** budget and is removed along with basemap
tiles when that category is cleared. **Land cover** includes registered WorldCover
copies. A land-cover cap can evict these copies, and clearing **Land cover** or
**Everything** can remove them even with caps disabled. Keep the external originals
for re-import. Automatic eviction skips WorldPop rasters and uncategorized files.

See [Data sources and caches](../reference/data-sources-and-caches.md) for paths,
categories, and network endpoints, and [the detailed data guide](../data-and-caching.md)
for mirror administration.
