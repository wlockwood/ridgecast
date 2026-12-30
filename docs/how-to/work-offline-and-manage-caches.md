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
selected nodes), **Selected-node coverage**, or **Current Site Finder task**.
For coverage, first select the radios and set their ranges as you
would for [calculating coverage](generate-and-export-coverage.md#calculate-coverage).
The check uses the selected radios and their calculation radii.
Hidden and disabled sites and markers are skipped. Unique Coverage includes
the comparison radios. The request freezes the geometry, sampling resolution,
refinement and applicable source requirements. Set profile spacing for links
and add checks for any extra datasets you plan to use. Changing the network,
selection or request invalidates the older report.

Site Finder uses the locked search area when one is set and the visible map
otherwise. With **Target points**, it checks along the direct paths to the
selected targets, including targets outside the search area. Candidate origin
sampling and possible refinement locations count toward the probe cap. A
capped report cannot confirm readiness. Narrow the search, choose fewer targets,
reduce refinement, or increase the probe cap. The optional basemap check covers
the search area for a Target Points task.

To check or prepare LiDAR, select **Measured obstruction surfaces** in this
dialog; it is off by default, even if LiDAR is enabled in the calculation
settings. First choose ITM / Longley-Rice and enable **LiDAR along eligible
node-to-node links** for a link task, or **LiDAR inside each node's land-cover
blob** for coverage. The measured-surface row reports when the chosen model or
scope is disabled. The checkbox adds a readiness check. Enable the calculation
setting separately. Site Finder uses categorical land-cover heights when
clutter is enabled, and its readiness check omits measured surfaces.

**Check task from disk** opens fresh terrain, land-cover and population readers
without contacting providers. It reads the raster blocks at the requested
locations even if you already viewed them on the map. **Verified** means the
checked locations have usable data for that layer. **Missing** and **Partial** indicate
gaps. **Unavailable** means a requirement could not be checked or its source is
disabled. **Check limit reached** means the app could not check the whole task.
Valid sampled elevations, land-cover categories, population and surface heights are
counted separately from file inventory. NoData, corruption, a disabled source,
or an extent without source coverage cannot establish readiness. RF calculation
cache reuse is explicitly separate from source-data availability.

For example, if **Terrain elevation** is verified but **Population** is missing,
you can still study the radio path. Omit population grading and ambient noise
only if your question allows it. An unavailable population sample leaves the
number of people served unknown. A valid pixel containing zero means zero people.
Restore the constrained WorldPop file for the affected country or prepare it
online, then check again. For a damaged terrain tile, restore a good copy or
remove the affected tile in **Tools → Tile Manager Mode** before preparing it again.

The desktop saves the latest check in `offline-readiness-v1.json` under the
terrain cache root. It records fingerprints of the request, sources and sampled
terrain, land-cover, population and measured surface files, the cache generation
and the result for each layer. The optional basemap and water checks decode cached
tiles again each time but do not track replacement of individual tiles. The check cannot
reserve those files against eviction. Changes to the task, sources or managed
cache invalidate the displayed result. If the same task now uses different
files or sources, **Stale** asks you to review that change and check again.
Use **Check task from disk** after copying files by hand. If a registered
land-cover crop is missing, the check lists the affected crops and counts
usable categories from other sources. Restore or re-import missing crops if
your study depends on them.

With **Work Offline** enabled, RidgeCast automatically rechecks the selected
task when you recalculate links, run selected-node coverage or start a new
Site Finder scan with the same checked inputs. If a required layer has gaps,
review the rows and choose **Run with available data** to accept them, or close
the window to cancel. A newer coverage run cancels a pending request for
selected-node coverage. During a link recheck, RidgeCast removes outdated
links and marks the graph incomplete. If you cancel, refresh the graph later
with **Settings → Recalculate All Links & Coverage** in Basic or **Analysis →
Recalculate → All Links** in Advanced. A link check covers the selected paths
even when the solver also updates other links.

A changed selection, a different task, a preview or a refinement needs its
own check before you rely on it.

The probe cap is at most 50,000, selected link pairs at most 256, preparation at
most 512 terrain tiles and population preparation at most 16 country products.
An exceeded cap is never a ready result. Narrow the requested task or use a
coarser actual calculation setting before preparing it. Download estimates are
rough planning figures; country files and public measured surfaces have variable
size. A report describes the requested sampling, rather than certifying every
pixel in a rectangular region.

With Work Offline turned off and downloads not paused, **Prepare selected requirements online** plans the
bounded requests, prepares missing data and rechecks it. **Cancel task work**
cancels that worker and its logical download tickets while unrelated downloads
continue. A transfer already inside an HTTP call stops at its next bounded
timeout/checkpoint. Normal download pause, cancel and offline controls also apply.
Public measured-surface preparation follows selected link corridors and at most
16 coverage or Site Finder probe locations. Larger missing surface requirements
are reported as capped. Registered surveys and disk-cached public surfaces are
also checked. Only heights accepted by the active ground policy for the selected
corridor or clutter blob count as ready. A missing measured sample can use the
configured land-cover estimate.
The [LiDAR source guide](../reference/lidar-source-catalog.md#automatic-source-selection)
describes the controls and how to inspect a completed link. Readiness checks
sample the requested task; they do not identify the source at every location.
After coverage completes, open **Results → Run details**. When recorded,
**Measured surface unavailable for … radios** reports the number of radios
whose run fell back; this is a run-level warning, not a per-location source map
or proof that every other point had measured data.

For links and coverage, if you enabled **Estimate missing clutter from global terrain models**, look for
**Modeled clutter fallback** in the report. Preparation also fetches the GLO-30
surface where GEDTM30 supplies the ground elevation. If the row asks for both
sources, enable them under **Terrain Data Sources** in **Terrain & Geodata
Settings** or turn off the estimate, then check again. Where both sources are
enabled but a valid pair is missing, the calculation can still run with other
available inputs. **Verified** means all checked locations either had a valid pair
or used a different elevation source that needs no pair. This includes locations
where GLO-30 already supplies the surface. **Partial** or **Missing** means
some checked locations lacked a required input. Run the intended calculation
before disconnecting and use its link badge or coverage report to see whether
it actually sampled the estimate.

**Check active basemap tiles** verifies the selected background over the task's
bounding rectangle at each requested zoom. It counts decodable images in the
disk cache used to draw the map offline. Checks cover up to 512 tiles. Choose
**Topographic** and request at most 16 tiles to prepare missing images online,
one at a time. Road and Satellite can reuse tiles cached by interactive viewing.
The Road provider prohibits offline prefetch, and the Satellite endpoint uses
a separate service for licensed offline exports. [OpenStreetMap tile policy](https://operations.osmfoundation.org/policies/tiles/) ·
[Esri imagery export](https://support.esri.com/en-us/knowledge-base/problem-unable-to-export-a-tile-package-from-the-world--000014855)

With **Exclude fully water** enabled, Site Finder checks categorical land cover
and regional vector water. The water row checks up to 256 source-detail tiles
covering the search rectangle and its edge cells. It verifies each tile's digest
and decodes its geometry. A valid empty tile supplies evidence of land.
Preparation can fetch missing metadata and detail tiles. If the detailed data
exceeds the scan's snapshot memory budget, narrow the search area. The scan
retains candidates whose available sources cannot classify them as fully water.
Both map rows are optional for the RF readiness summary.

[Registered local rasters](register-local-raster-sources.md) are restored from
their checked content copies. Corrupt or replaced copies are reported and require
an explicit re-import. Recheck the task after changing sources or preparing more
data, then enable **Downloads → Work offline** and run the intended calculation.

## Prepare an area for offline work

Switch to **Advanced** at the right end of the menu bar. In **Custom**, set
**Layers Drawer** to **Advanced** for **Prepare Offline Area…**.

This dialog checks and downloads terrain and land-cover tiles. NLCD takes
priority in the US, with automatic land-cover sources available elsewhere and
around gaps. The first northern Greenland MODIS download uses a shared 132.5 MB
file that can supply new crops offline. Use the
separate checks below for regional water, basemap imagery, LiDAR, population
and calculated results.

1. While online, open **Layers → Data preparation → Prepare Offline Area…**.
   Enter the west, east, south, and north coordinates in decimal degrees, or
   choose **Use Visible Map** to copy the current map extent. You can edit the
   coordinates afterward; panning the map does not change the selected region.
2. Choose **Check Availability**. RidgeCast checks local terrain and land-cover
   files in the background and counts unreadable and missing tiles. It flags a source with
   no applicable tiles. The report describes a cache snapshot. Changing cache
   folders, clearing inspected caches, or changing sources requires a new
   check. If a count is capped, split the region into smaller parts.
   Choose [**Sample four layers**](../reference/data-sources-and-caches.md#sample-four-layers)
   to check terrain, land cover, LiDAR and population along both diagonals
   without downloading anything. Use **Cancel sampling** to stop the preview.
   Only the task checker tests the locations your calculation needs.
3. Choose **Download Missing Tiles** while online if the completed check reports
   missing tiles and the counts are below the cap. Watch the remaining counts
   and the **Downloads** window for failures. Hover over a failure for details.
   **Retry supported failures** retries terrain and land-cover transfers from enabled
   sources. FCC, population, and LiDAR rows point back to their own controls.
   Water rows show what requested the tile. A water failure from a Site Finder
   scan offers **Open Site Finder**. The area check opens tile files. Use
   the task checker above to validate sampled data and detect NoData.
   **Cancel Downloads** stops active downloads from all tasks.
4. Open **Layers** on the map and show the terrain overlay, then pan at the needed
   zooms while online to request regional water. The task checker does not prove
   that regional water is complete; repeat a water-excluding scan offline before
   departure and inspect the result. Run the links and coverage you expect to use so their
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

## Troubleshoot missing data at a point

Right-click the location or node and choose **Details at Point → Troubleshoot
data…**. The **Data at point** section in **Downloads** checks for usable
cached ground elevation and land cover, and for surface data already loaded in
memory at those coordinates. Expand **Recent transfers that cover this point**
to see results from requests whose recorded areas contain the point. You can use
this check offline or choose **Check cache again** after preparing the area.

Expand **Source results (this session)** to see which endpoints delivered data,
returned no data, or failed during recent use. **Source settings…** opens the
separate sample tests for supported sources. See [Source results and sample
tests](../reference/data-sources-and-caches.md#source-results-in-downloads).

## Move the cache to another disk

1. Switch to **Advanced** at the right end of the menu bar. In **Custom**, set
   **Top Menu Bar** to **Advanced**. Open **Settings → Terrain & Geodata Settings**.
2. Choose a new cache directory.
3. Select **Apply Cache Folder** beside the path. Switching cancels active
   downloads once the target cache and registered local sources are ready.
4. Confirm that the dialog reports the new active root and that new work uses it.
5. Check that registered DEMs, surveys, and categorical crops still supply data,
   then restart RidgeCast and recheck them. RidgeCast redirects new cache work
   and continues to use the recorded paths for registered rasters. Keep their
   backing files at those paths, or explicitly re-import them and verify the
   replacement registrations before moving or removing the old tree.

Keep the external originals and registration settings with your backups. A
[portable project bundle](../reference/files-and-formats.md#portable-project-bundles)
can include registered rasters within its size limits. Protect the old cache
while retaining it because it can reveal downloaded study areas and derived
results. Each RidgeCast installation needs its own writable cache root.

After moving to another volume, open **Settings → Performance & Calibration…**
and press **Start benchmark** to measure LiDAR preparation on the new volume.
The benchmark works offline using generated point clouds and temporary files.
Cancellation removes its scratch files and retains prior calibration. Existing
prepared surfaces keep their normal freshness and reuse rules when the selected
CPU/GPU backend changes. See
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
tiles when that category is cleared. **Land cover** includes registered WorldCover and CLCplus
copies. A land-cover cap can evict these copies, and clearing **Land cover** or
**Everything** can remove them even with caps disabled. Keep the external originals
for re-import. Automatic eviction skips WorldPop rasters and uncategorized files.

See [Data sources and caches](../reference/data-sources-and-caches.md) for paths,
categories, and network endpoints, and [the detailed data guide](../data-and-caching.md)
for mirror administration.
