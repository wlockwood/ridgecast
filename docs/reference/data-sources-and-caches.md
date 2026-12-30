# Data sources and caches

RidgeCast downloads public data on demand and stores it locally. Built-in
sources require no API keys.

## Sample four layers

In **Layers → Data preparation → Prepare Offline Area**, set the bounds and
choose **Sample four layers**. This read-only check works offline. It reopens
local files and samples two diagonal paths using the link checker, with up
to 20 probes. It may take time to hash large country rasters. **Cancel sampling**
stops just this check. Run **Offline task readiness** for your actual geometry
before leaving. The diagonals can miss gaps elsewhere.

Each layer shows the number of usable probes and the age of the disk check.
Resolutions are approximate. An unknown year or delivery origin means
RidgeCast lacks that metadata. The terrain and land-cover rows show the
sources that supplied samples under the current settings. A fallback can
supply a valid pixel after a preferred source leaves a gap. LiDAR depends
on the current link corridor and ground settings. Check land cover separately
when measured heights are missing.

Population uses WorldPop 2020 UN-adjusted constrained rasters. The approximate
country catalog can include neighboring countries and omit territories.
**No sampled source** means no usable sample was attributed to that country.
It can mean a missing file, NoData, an overlapping country, or a probe outside
the raster. Only the first 16 candidate countries are checked.
The rest show **Not checked · country limit**. Narrow a capped
request. A valid zero counts as a sampled pixel. Missing data stays unknown.

Configured population routes reflect enabled secure sources, including a
mirror override. A temporary cooldown is a reason to retry later. It says
nothing about country coverage. Downloads can change order across equivalent
sources. A session download label requires a matching cached path and SHA-256.
A download with **no usable sample** identifies a verified
file that supplied no population value along the paths. The fallback label
means an earlier route failed or deferred. Older files and
manual copies can verify locally with unknown origins. Downloading a file
alone cannot establish usable coverage.

## Data providers

| Data | Available sources |
| --- | --- |
| Basemaps | OpenStreetMap, OpenTopoMap, Esri World Imagery |
| Elevation | Static USGS 3DEP 10 m and Copernicus GLO-30 by default. GEDTM30 modeled ground, dynamic USGS 3DEP and legacy Skadi/SRTM HGT are optional. Local DEMs require registration. |
| Land cover | MRLC/NLCD 2021 in the contiguous US, NLCD 2016 in Alaska, or NLCD 2001 in Hawaii where available; registered ESA WorldCover or Copernicus CLCplus crops; then automatically downloaded ESA WorldCover 2021 v200, Canada Land Cover 2020, and a coarse MODIS fallback in northern Greenland |
| Water outlines and candidate placement | Regional OpenFreeMap / OpenMapTiles water polygons from OpenStreetMap; cached land cover can also determine candidate placement. Bundled Natural Earth is a display-only fallback. |
| LiDAR | Local surveys and public point clouds or numerical surface rasters in the [source catalog](lidar-source-catalog.md) |
| Population | WorldPop 2020 UN-adjusted constrained rasters via the RidgeCast mirror and WFP / Source Cooperative |
| Amateur licenses | FCC ULS bulk amateur archive |
| Geocoding | U.S. Census geocoder and postal-area data |
| Node sources | User-configured URLs |

For the Canadian high Arctic beyond WorldCover's supported latitude, RidgeCast
requests bounded ranges from [Natural Resources Canada's 2020 Land Cover of
Canada](https://open.canada.ca/data/en/dataset/ee1580ab-a23d-4f86-a09b-79763677eb47).
It projects the source's 30 m classifications into one-arc-second crops and
maps NALCMS classes approximately to RF categories. Registered crops retain
priority; WorldCover remains the automatic source below 82.75° N. The published
raster bounds reach approximately 84.456° N, but individual pixels can be NoData.
A crop uses approximately 150 MiB of temporary working memory, and only one
Canada crop is prepared at a time. Beyond those sources in northern Greenland,
RidgeCast uses a coarse [2021 MODIS MCD12Q1 v061 Type 1 mosaic](https://zenodo.org/records/8338928)
where available. It first downloads and verifies a shared 132.5 MB file and then
resamples its roughly 500 m classes to one-arc-second crops; this does not add
detail to the original data. The mosaic is distributed under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/):
credit Rolf Simoes / OpenGeoHub and MODIS MCD12Q1, link the license, identify changes,
and comply with its share-alike terms when sharing adapted data. RidgeCast embeds
this attribution in its cached crop. MODIS classification and shoreline errors
are possible; outside the available data, classifications remain unknown.

Downloaded or queried data can disclose the geographic area being studied to
the selected provider. RidgeCast has no telemetry, analytics, crash reporting,
or automatic update check. The in-app update check is user-initiated.

## Missing terrain and disabled datasets

Both coverage calculations and the terrain display honor each raster's NoData
values. A blank pixel in a higher resolution dataset falls back to an enabled
lower resolution dataset, such as Copernicus GLO-30. A downloaded USGS tile can
contain blank areas outside its actual survey coverage; the tile's presence
does not mean every point has an elevation.

Coverage still renders the portions it can evaluate. In TX or RX coverage,
**purple cells** mark
potentially reachable locations where missing terrain prevents a result and no
selected site supplies a reachable result. With coverage patterns enabled, the
2D map also marks them with `?`. They are excluded from coverage and population
totals, and incomplete per-node results are not saved in the coverage cache.
Two-way coverage does not use the same purple display; check **Results** for
missing terrain and incomplete paths.

When a disabled dataset may fill those gaps, a completed calculation offers:

- **Enable dataset _dataset name_ and try again** - saves that dataset's enabled
  setting and recalculates the same coverage. It can use cached tiles and
  download additional tiles while online. It is unavailable while the
  application benchmark runs; the offer stays open until the benchmark ends.
- **Continue without _dataset name_** - keeps the available coverage and leaves
  the dataset disabled.
- **Don't ask again** - disables these prompts for all terrain datasets and
  saves that preference, whichever action you choose.

The prompt is enabled by default. Restore or disable it with **Ask to enable
missing terrain datasets** under **Settings → Terrain & Geodata Settings →
Terrain Data Sources**, where you can also enable datasets yourself. The dialog
shows this location. Switch to **Advanced** at the right end of the menu bar
to open it, or set **Top Menu Bar** to **Advanced** in **Custom**. Enabling a
dataset leaves **Work Offline** enabled.
Only cached tiles can be used until you return online. A suggested dataset may
provide missing terrain, but its availability is not guaranteed.

The prompt also considers missing paths where another node supplies coverage.
Those cells keep their available result, but their serving-node or redundancy
result may be incomplete until all selected nodes can be evaluated.

## Elevation source cascade

Full-resolution elevation lookups try the sources below in priority order and
return the first one that answers. The coarse terrain overlay can use a 3DEP
overview before the dynamic service. You control
which sources are enabled and whether local bare-earth DEMs are checked first
(default) or after built-in sources. A new installation has no registered DEMs.

| Order | Source | Enabled by default | Used when |
| --- | --- | --- | --- |
| 1 | Registered local bare-earth DEM | local preference on, sources added manually | the point lies inside a valid, non-NoData pixel of an enabled local DEM. With **Prefer local DEM before built-in terrain** off, local DEMs are tried after the built-ins (step 7) |
| 2 | USGS 3DEP dynamic service (`Us3dep`), at the target resolution (3 m default) | **no** (opt-in) | only inside the 3DEP coverage rectangles below |
| 3 | 3DEP static 10 m tiles from the configured S3 mirrors (`Us3depS3`) | yes | only inside the 3DEP rectangles; this is the normal United States source |
| 4 | GEDTM30 modeled ground | no (experimental opt-in) | where available between 65° south and 85° north; an approximately 30 m statistical estimate, not a ground survey |
| 5 | Copernicus GLO-30 (`Glo30`) | yes | anywhere; a surface model that can include buildings and vegetation, not a guaranteed bare-earth DEM |
| 6 | Legacy Skadi/SRTM `.hgt` | no | anywhere |
| 7 | Local DEMs (when **Prefer local DEM before built-in terrain** is off) | when enabled | the point lies inside an enabled local DEM not overridden by built-in sources |
| 8 | The constant **fallback elevation** (100 m default) | always | nothing above answered |

The sampler tags that constant as fallback. Coverage treats it as missing
terrain rather than a valid profile sample. Some link models can use the constant
for an estimate; complete P.1812 requires terrain data.

The 3DEP rectangles (`is_probably_3dep_coverage`) are the contiguous United
States (-125 to -66 longitude, 24 to 50 latitude), Alaska (-170 to -129, 51 to
72.5), Hawaii (-161 to -154, 18 to 23), Puerto Rico and the Virgin Islands
(-68.5 to -64, 17 to 19), Guam and the Marianas (144 to 146.5, 13 to 22) and
American Samoa (-172 to -168, -15 to -10). They are deliberately generous
rectangles, not national borders, which is why a 3DEP tile can still contain
NoData (for example, the Canadian side of a border tile).

The [OpenGeoHub GEDTM30 v1.1 dataset](https://zenodo.org/records/15689805)
uses the EGM2008 vertical datum and is a modeled estimate produced from
multiple sources; its provider labels this release for testing and licenses it
under CC BY 4.0. Retain the dataset citation and attribution when publishing
results. Source errors
and missing pixels fall through to the next enabled source. RidgeCast requests
only the required parts of its large global raster and caches one-degree crops.
Preparing one crop needs roughly 128 MiB of working memory, even when the
retained tile-cache budget is set below that amount. The number of concurrent
crops follows the configured download limit and current memory allowance.
Compare against trusted local ground surveys before using it for decisions.

3DEP, GEDTM30 and GLO-30 have configurable vertical offsets. In **Terrain &
Geodata Settings**, the GEDTM30 offset appears when that source is enabled;
change it only when you have independently established an alignment to other
terrain data. Each local DEM also has
its own offset, edited in the selected display units. The imported GeoTIFF
elevations must be in metres.

### Terrain overviews

A decoded 3DEP 10 m tile is about 467 MB, and a state-sized map view touches
dozens of them. Each 3DEP overview file (`.ovr`) in the `3dep13_overview` folder
of the terrain cache therefore stores up to two derived grids built from the full
tile:

- **Visual overview grid (`1080 × 1080`, ~4.7 MB):** about 100 m per cell, using
  the mean of the 10 m pixels it covers with a light sharpening so ridgelines
  keep their local contrast. When a map pixel spans 50 m or more, the map overlay
  draws from this grid instead of decoding the full 3DEP tile.
- **Exact-minimum elevation trailer (`180 × 180`, ~129 KB):** stored unsharpened
  at the end of v3 `.ovr` files, where each cell records the lowest 10 m pixel
  across its footprint plus a 1-pixel border margin so edge interpolation cannot
  miss a lower neighbor. The [network link pre-screen](#network-link-results)
  seeks straight to this trailer to establish guaranteed terrain lower bounds
  without decoding the 467 MB tile or loading the 4.7 MB visual overview.
  Existing v1/v2 overview files from earlier releases continue serving the map
  overlay without error (v2 still supplies a whole-tile minimum for the
  pre-screen, while v1 omits it until rebuilt); clearing **Terrain** in cache
  budgets—or deleting `3dep13_overview`—rebuilds them as v3 on demand.

- Overviews are built once per tile, in the background, from tiles already on disk
  without downloading anything or holding the whole decoded tile in memory at once.
  Until a tile's overview exists, its part of the map overlay fills in from other
  enabled sources, then redraws when the overview is ready.
- An overview is rebuilt automatically when its source tile changes. Deleting the
  `3dep13_overview` folder is safe: overviews rebuild the next time they are
  needed. They count toward the **Terrain** cache budget and are removed with it.
- Final propagation, link profiles, coverage, and elevation readouts always use the
  full-resolution terrain data (as does the map overlay when zoomed in below 50 m
  per pixel).
- Only the 3DEP 10 m source has `.ovr` overview files; other sources are far
  smaller per tile.

### NoData gap-fill chain

NoData is handled per *pixel*, not per tile. A source that has the tile but a
NoData pixel at the point does not answer, and the lookup continues down the
configured cascade above, including registered local DEMs in the configured
position. Elevation values are also
sanitised on decode: the SRTM void value (-32768) and anything below -1,000,000
or above 10,000,000 m (and any non-finite value) become NoData, and bilinear
sampling drops NoData neighbours and re-weights the rest, so a hole shrinks
rather than poisoning a whole sample.

Two rules limit downloads in this chain. The 3DEP S3 mirror's tiles are large
(about 400 MB for 1 degree), so it may *start a download* for a point only when
the dynamic service is disabled, or has returned NoData or failed for that
point; while the dynamic service is merely still downloading its own tile the
mirror answers from cache only. And a **confirmed-missing** GLO-30 tile (the
provider has no tile over open ocean) is treated as 0 m when **Assume missing
GLO-30 tiles are ocean** is on (default); a tile that merely failed or is still
pending is never assumed to be ocean.

Coverage runs prepare terrain before computing. For each 1-degree cell they
queue a job for the preferred source, then, only if that tile has any NoData
pixels not already filled, the lower-priority enabled sources in the same
order. A cell already covered completely by an enabled local DEM, or already
decoded or confirmed absent, needs no acquisition. Outside the 3DEP rectangles,
GEDTM30 supplies ground first when enabled and available. GLO-30 and legacy
Skadi follow in the order shown above. The optional modeled clutter fallback
also prepares GLO-30 wherever it needs to pair a surface with GEDTM30 ground.

### Mirror failover

3DEP static and GLO-30 tiles use editable HTTPS mirror templates. RidgeCast
spreads different tiles across healthy equivalent mirrors, favoring endpoints
higher in the preference list. The same tile keeps a stable first choice while
the configured endpoints and their health stay the same.

- If a mirror reports that a tile is missing, RidgeCast checks the other
  enabled mirrors. Terrain records NoData only when all enabled mirrors report
  the tile missing. A successful mirror can confirm that the tile was expected
  at an earlier endpoint.
- Connection failures, server errors, and rate limits can delay further
  requests to the affected backend. Requests can use healthy equivalents while
  that backend waits. A later transfer checks whether the backend has recovered.
- RidgeCast validates the raster before caching it and refuses transfers above
  2 GiB. Work Offline refuses new transfers without recording source failures.

See [Mirrors and the fallback chain](../data-and-caching.md#4-mirrors-and-the-fallback-chain).

The dynamic 3DEP service is a different path: it is not mirrored, and its
two-step ArcGIS export result is accepted only if the returned file URL has the
same origin as the service.

## Local raster registration

Registered local rasters (see [Register local terrain, surveyed surfaces, and
global land cover](../how-to/register-local-raster-sources.md)) are validated at
import:

| Limit | Value |
| --- | --- |
| File size | 128 MiB |
| Pixels per raster | 16,000,000 |
| Decoded rasters held at once, per store | 16 |
| Decoded memory, per store | 256 MiB |
| Registered bare-earth DEMs | 16 |
| Registered DSM/DTM pairs | 8 |
| Registered categorical crops, combined | 16 |

A DSM/DTM pair keeps two decoded rasters in the surface store (the derived
obstruction height and the DTM), so eight pairs exactly fill its 16 slots.
Replacing the whole set is all-or-nothing: if the new set exceeds the count or
memory budget the existing set is left untouched.

Every source records a **role**: `BareEarthDem`, `SurfaceDsm`, `SurfaceDtm`,
`EsaWorldCover2021`, `ClcplusBackbone2021`, `ClcplusBackbone2023`, or
`ObstructionHeight` (derived: `max(DSM - DTM, 0)`). The
role is stored in the manifest under those names and fixes validation: all
elevation roles must be in metres with a non-empty declared vertical
datum, and only `SurfaceDsm`/`SurfaceDtm` can form a pair. Each source is
identified by the SHA-256 of its bytes; a cached copy whose hash or georeference
no longer matches is refused on restore rather than used.

## Regional water

While online, RidgeCast acquires regional water polygons from
[OpenFreeMap](https://openfreemap.org/), using the
[OpenMapTiles](https://openmaptiles.org/) `water` layer derived from
[OpenStreetMap](https://www.openstreetmap.org/copyright). No API key is needed.
Terrain rendering uses detailed cached polygons, including island holes and
fractional shoreline transparency. A valid tile with no water polygons is known
land; it does not fall back to a coarse ocean mask.

At overview zooms below 6, the display uses its bundled Natural Earth fallback.
Above the source's published maximum zoom, it reuses that source's parent tile.
Missing or unusable regional tiles fall back to available cached land cover and
Natural Earth for display. The bundled mask is display-only. Site Finder can
exclude a candidate only from a complete, detailed cached polygon footprint or
known all-water cached land cover; missing and mixed footprints remain eligible.
These outlines do not change RF water weights, clutter classes, or elevation.

Raw vector tiles and source metadata persist under `water_vector/` in the active
cache root, sharing the **Map tiles** disk budget and clear action with basemaps.
Expected cancellations are summarized by reason, including viewport changes,
source refresh, Cancel All, cache clearing, and shutdown. They do not indicate a
disk failure. Completed validated tiles remain reusable under their original
source even if the view changes. Actual cache-write failures identify the tile,
source, failing filesystem operation, payload or sidecar path, error kind, and
OS code.
Acquisition uses two workers and a queue of at most 64 tiles; the service's
managed decoded geometry cache is limited to 64 MiB. Offline, pause and cancel
controls apply. An area request can queue water asynchronously, but a running
Site Finder scan freezes the currently available cached geometry and does not
wait for missing water. See [water provenance](water-mask-provenance.md) and
[offline preparation](../how-to/work-offline-and-manage-caches.md).

## Source results in Downloads

Open **Downloads** from the status bar and expand **Source results (this
session)**. For each tracked dataset and endpoint, RidgeCast reports how many
transfers succeeded. Terrain readers can check a whole file, while a LiDAR
reader can make separate transfers for inventory records, headers and parts of
a point cloud. A successful transfer can still leave gaps in the requested area.

The percentage divides the number of successful transfers by the sum of successes,
transfer errors, and missing objects that were expected to exist. An equivalent
mirror supplying the same object can confirm that it was expected. Routine
NoData, local storage errors, and work deferred during a retry wait have their
own counts. Cached data and canceled transfers do not affect the percentage.
The numbers reflect this computer's session and the places it requested.

Expand an endpoint to see recent outcomes and any retry wait. **Copy source
details** copies the counts and recent summaries for support. The copy includes
endpoint addresses without request paths or credentials. **Source settings…**
opens the settings where you can run the separate sample tests below.

## Testing mirrors and sources

Switch to **Advanced** at the right end of the menu bar. In **Custom**, set
**Top Menu Bar** to **Advanced**.

Open **Settings → Terrain & Geodata Settings → Mirror Preferences** and click
**Test** beside a source, including a disabled source. Reorder sources with the
up/down buttons. Tests bypass cached files and contact only the selected source;
they download a sample, validate its GeoTIFF metadata, and decode a pixel block.
They do not populate the application cache. Only one test runs at a time.

Population tests try Switzerland, Belgium, the Netherlands, Denmark, then
Austria, stopping and reporting success as soon as one country works. GitHub
sources honor the **7z parts** setting and extract the expected constrained TIFF.
Terrain mirror tests read small HTTP ranges for representative US locations
(10 m) or European countries (GLO-30), stopping after the first valid sample.
The dynamic 3DEP test requests a small Seattle area at 3 m output spacing.

The **USGS 3DEP dynamic service** entry has no editable mirror list: it uses
USGS's multi-resolution elevation service rather than static country/tile files.
Enable it under **Terrain Data Sources** and select the target resolution there.
Requesting 3 m output spacing does not guarantee native 3 m detail everywhere;
USGS's available source resolution varies by location. The static USGS mirrors
listed separately supply approximately 10 m data.

Tests cap total population downloads at 64 MiB, archive extraction at 128 MiB,
and terrain range downloads at 8 MiB. Archive tests accept COPY, LZMA, and LZMA2
compression, limit headers to 64 KiB and dictionaries to 64 MiB per block, and
require the expected TIFF at the archive root. A test has a 90-second deadline; **Cancel**
or the deadline may take up to another 25 seconds to interrupt a pending request.
**Work Offline** and paused downloads disable testing. Editing or removing a
source cancels its current test and clears its prior result.

A failed test means none of these samples could be validated within the limits;
the source might still serve other areas. Hover the failure message for each
sample's error. A successful test confirms that sample, not the entire dataset.

## Default locations

Treat **Settings → Terrain & Geodata Settings** as authoritative because it shows a
custom or migrated cache root. Switch to **Advanced** at the right end of the
menu bar, or set **Top Menu Bar** to **Advanced** in **Custom**.

| Platform | Large cache root | Configuration directory |
| --- | --- | --- |
| Windows | `%LOCALAPPDATA%\ridgecast\ridgecast\cache` | `%APPDATA%\ridgecast\ridgecast\config` |
| macOS | `~/Library/Caches/com.ridgecast.ridgecast` | `~/Library/Application Support/com.ridgecast.ridgecast` |
| Linux | `~/.cache/ridgecast` or `$XDG_CACHE_HOME` | `~/.config/ridgecast` or `$XDG_CONFIG_HOME` |

Cache directories hold downloaded data and may also contain the backing copies
for registered DEMs, surveys and categorical crops. Back up the authored network,
registration settings, external originals and registered copies. See [Moving the
cache](../data-and-caching.md#moving-the-cache) before clearing or relocating
those files.

## Cache behavior

Use the Advanced **Top Menu Bar** for the Settings paths in this section. The
**Cache limits are disabled** warning also opens the budget controls through
**Open cache settings**.

Supported tiled terrain TIFFs decode native blocks on demand. Prepared circle,
corridor and profile requests share those blocks and retain active data through
leases; unpinned blocks can be evicted independently. Read errors remain retryable
and separate from real NoData. See [Terrain blocks, circles and profiles](terrain-subtile-access.md)
for request shapes, sampling, memory allowances and full-raster fallback behavior.

- Terrain, land-cover, surface, FCC, geocoding, node-source, and coverage data
  have separate storage. Basemaps and regional water share **Map tiles**.
- **Land cover** includes registered categorical crop copies. Eviction under a
  land-cover cap or clearing **Land cover** or **Everything** can remove those
  copies. Keep the original crops outside managed cache paths for re-import.
- Configured budgets are applied per category, so one category does not evict
  another.
- In-memory decoded terrain tile retention (used by propagation and coverage)
  is configured under **Settings → Terrain & Geodata Settings → Memory & Disk Budgets → Decoded Tile Memory**.
  **Automatic** shares a retention allowance of up to 20% of physical RAM across
  terrain sources, link-solving workers, and decoded prepared surfaces. Shared
  allocations count once. A 64 GiB system can retain about 12.8 GiB when memory
  is available; this is a retention allowance, not an upfront allocation.
  The allowance also leaves a reserve of 10% of physical RAM (at least 512 MiB,
  at most 4 GiB) available to the rest of the system. It adds existing decoded
  residency back when calculating headroom, so filling the cache does not lower
  its own allowance. Memory readings and idle trimming refresh every five seconds
  on a background thread. Recently accessed terrain gets a 30-second eviction
  grace period, and pinned calculations can keep allocations alive after eviction;
  these working sets may exceed the allowance. This is not a hard process-memory
  limit and does not cover temporary decoder buffers or every other application cache.
  **Manual** retains the saved 512 MiB–32 GiB per-source setting (default 4 GiB).
  Link workers honor that same allowance and share unchanged, validated GeoTIFF
  allocations with the desktop cache while running; a tile becoming available
  after the worker starts can also be reused without another decode. Switching
  modes preserves the manual value. Older settings using the historical 2 GiB or 4 GiB defaults
  select Automatic; other existing budgets stay Manual. System queries use
  Windows physical-memory counters or Linux `MemAvailable` (including cgroup v2
  limits). If a query fails or the platform is unsupported, Automatic uses a
  conservative combined 512 MiB allowance. Settings displays the effective
  allowance, unique retained allocations, physical RAM, and available RAM.
- WorldPop rasters and uncategorized files are not automatically evicted.
- Population cache loading requires `*_ppp_2020_UNadj_constrained.tif`; legacy
  unconstrained files are ignored. See [Acquire tiles and publish a mirror](../how-to/publish-a-worldpop-mirror.md)
  for the download/upload scripts and offline installation.
- **Compact** tests cached terrain and LiDAR surface TIFFs for savings and
  replaces a qualifying raster with a compressed version. Terrain compression
  requires at least 10% savings.
- Changing the cache root redirects new work. Registered sources keep their
  recorded paths. Verify each registered input after the move and again after
  restart. Keep the backing files at those paths or re-import them explicitly.
- Concurrent use of one cache root by several installations is unsupported.

### LiDAR cache reuse

LiDAR has two persistent layers: downloaded point-cloud tiles under `lidar/tiles/`
and derived raster crops under `lidar/surfaces/`. Raw tiles are shared across
nodes and links for the same survey and tile key. A different crop, direction,
or corridor layout can need another raster build while reusing those raw files.
The tile planner checks the files themselves before scheduling missing data.

Prepared crops are reused by exact request identity or when a compatible crop
contains every requested polygon. New multi-part corridor crops record all their
polygons, so a later request can reuse a later segment. Older crops retain exact
reuse and spatial reuse of their recorded first polygon. Existing files are kept;
there is no need to clear the cache. A complete prepared hit gets memory priority
over overlapping fragments, which remain available to fill cells without usable
samples. Overlap alone does not prove that a whole new corridor is covered.

Enabling a node considers candidate links before their final propagation results
are known. These candidates may extend beyond the links ultimately displayed.
Node progress badges also include shared corridor work at the other endpoint.
“Fetching LiDAR” reports dependency preparation; its tile-ready count is not an
HTTP-transfer count, since another concurrent task may have supplied a file.

### Coverage processing order

Coverage schedules sites using their full preferred terrain footprints and
possible enabled fallback tiles, including tiles already resident in memory.
It prefers work requiring fewer additional decoded bytes, then shared tiles
with upcoming sites. It admits up to four uncached sites at once, using the
union of their estimated footprints against Automatic's combined terrain
allowance or Manual's separate source allowances. Land-cover preparation uses
the smaller eight-tile automatic land-cover working set when admitting concurrent
sites. Each applicable source counts separately where Arctic crops overlap.
NLCD retains its separate 32-tile cache. A single larger site may run
alone and reload tiles from disk. Reservations last until each calculation
finishes; completed coverage-cache hits do not reserve terrain.

Only admitted terrain footprints are inspected and decoded from disk. Later
groups revalidate dependencies because a previously loaded tile may have been
evicted. Ready sites can calculate while another admitted site waits for data.
Original node identities, result tie-breaking and validated coverage-cache
surface snapshots are preserved regardless of processing order.

This is a greedy scheduling heuristic using nominal tile sizes and conservative
fallback estimates, not a globally optimal schedule or a hard memory limit.
A site whose own footprint exceeds the allowance is admitted alone after the
existing large-run confirmation. LiDAR planning and context admission retain
their existing budgets, and terrain's eviction grace period still applies.

### Coverage results

Completed per-node grids live in `coverage/` beneath the active cache root.
They use versioned, checksummed, losslessly compressed numeric values. Legacy
coverage `.bin` files are ignored and can be removed using **Clear cache… → Coverage** in **Settings → Terrain & Geodata Settings**.
GPU previews are not cached.

Reuse requires matching radio settings, calculation/grid versions, and local
data fingerprints. Terrain and land-cover fingerprints use regional file names,
sizes, and modification times; measured node surfaces include their raster
contents. Reloading unchanged tiles into memory does not invalidate coverage.
Within a coverage run, validated cache hits keep the exact measured-surface
snapshot used for validation. Preparing an overlapping crop for a newly selected
node does not restart those completed nodes during that run.
Adding, replacing, deleting, or compacting relevant cached tiles can invalidate
it. Validation does not contact providers to check for remote dataset updates;
manually editing cache files while preserving their size and modification time
is unsupported.

When measured LiDAR node surfaces are enabled, sites outside available land-cover
coverage with no surface request, sites confirmed outside LiDAR coverage
(persisted on disk for up to 7 days and invalidated when a covering surface is
built, catalog settings change, or on explicit recalculation), and cached
fallback grids in **Work Offline** mode reuse their cached grids immediately
without re-running preparation, including after restarting the app. If a site's
measured LiDAR surface failed transiently while online, RidgeCast re-checks for
LiDAR during preparation before reusing the cached fallback grid; a newly
available measured surface or an explicit recalculation triggers a fresh solve.

If data changes during a solve, RidgeCast retries the node once. A second changing
pass is displayed but not cached. Canceled or incomplete writes are not published.
Missing or corrupt entries are treated as cache misses.

Coverage has its own disk budget (1 GiB for a new cache-budget configuration).
Existing configurations with no Coverage field retain unlimited coverage storage.
Reads update last-use tracking, including a best-effort filesystem access stamp
for later sessions. Cache removal leaves the saved network intact.

### Network link results

A **network link solve** evaluates radio links between participating sites to find
which pairs exceed the signal-to-noise ratio (SNR) cutoff. Completed solves are
cached automatically under `links/` in the active cache root.

Before checking the cache, RidgeCast evaluates each site's modeled receiver
noise floor locally (combining thermal noise with your ambient-noise settings
and cached population/land-cover data) and includes those floors in the cache
identity. Re-evaluating an unchanged network with matching inputs and local
data—including after restarting the app—skips planning, surface preparation,
path sampling, and propagation, restores the saved link results (including a
valid solve with zero viable links), and displays **Reused cached network links**
on the status line.

When a fresh solve is needed, RidgeCast runs the following stages in order:

1. **Conservative pair pre-screen (eligible propagation models):** Before
   sampling full-resolution terrain corridors (narrow strips along each path) or
   planning LiDAR surfaces, RidgeCast quickly filters out pairs that cannot
   mathematically meet the SNR cutoff in **either** transmit direction, using
   strict lower bounds on terrain obstruction and path loss so viable links are
   kept:
   - *Supported and bypassed models:* RidgeCast provides three propagation
     models—the **Irregular Terrain Model (ITM / Longley-Rice)**, **Terrain
     diffraction (P.1812-inspired)**, and **P.1812-7 outdoor (ITU troposcatter
     correction)**. The pre-screen runs on **Terrain diffraction
     (P.1812-inspired)** solves and on **ITM / Longley-Rice** solves across
     20 MHz–20 GHz when **both** confidence and reliability are 50% or higher
     and the climate is not **Maritime Temperate, Over Sea**. **P.1812-7
     outdoor** (which models anomalous/ducting propagation), ITM outside
     20 MHz–20 GHz or below 50% confidence/reliability, and the
     maritime-over-sea climate bypass the pre-screen (evaluating every pair
     normally without pre-screen speedup).
   - *Practical behavior:* High-budget LoRa and VHF links that legitimately work
     past the smooth-Earth horizon are kept; links across high flat plateaus
     filter tightly without dropping mountain-to-valley links; and solid
     mid-path mountain walls inside the horizon are filtered out without
     dropping links through narrow low gaps. Individual link profiles remain
     available for inspecting any path regardless of this screen.
   - *How it screens pairs:* First, a quick latitude-band check (using latitude's
     near-constant ground spacing per degree) skips pairs too far north or south
     of one another to meet the SNR cutoff even in unobstructed free space. Next,
     RidgeCast reads site ground elevations and checks cached **minimum-elevation
     grids**—coarse grids where each cell stores the lowest pixel from the active
     primary terrain source in that cell plus a 1-pixel border margin so edge
     interpolation cannot miss a lower neighbor (180 × 180 trailers in cached
     3DEP v3 `.ovr` overviews, and 64 × 64 grids for loaded local DEMs and
     in-memory global tiles). Using cell minimums guarantees RidgeCast never
     overestimates terrain height: if even that lowest possible floor forces
     more Earth-curvature or mountain-wall diffraction/scatter loss than either
     transmit direction's RF budget can overcome, the real terrain cannot pass,
     while a narrow valley or pass keeps the cell minimum low and retains the
     pair. When coarse grids do not cover a corridor, the floor falls back
     conservatively to sea level (or a below-sea-level basin floor when either
     endpoint lies below sea level).
   - *Safety rules:* Missing or fallback site elevation, interrupted reads, or
     mid-run source changes err on the side of keeping the pair.
     **Ground-referenced** antennas (mounted above bare earth) use ground
     elevation directly; **surface-referenced** antennas (mounted on top of
     trees or buildings) add their known land-cover clutter (canopy/building
     height) when only categorical land cover is active, or add a conservative
     150 m ceiling above ground (or the highest configured clutter height, if
     larger) whenever LiDAR surfaces or the modeled global clutter fallback
     (GLO-30 minus GEDTM30) are enabled so hilltop canopy or rooftop sites are
     never underestimated.

2. **Optional LiDAR measured-surface planning (ITM only):** P.1812 models do not
   use the LiDAR surface-planning pass; when **ITM** measured-surface planning
   (building 3D LiDAR tree and building surfaces along corridors) is disabled,
   the solve skips this pass and goes straight to preparing full-resolution
   terrain profiles (ordinary terrain propagation and land-cover clutter still
   apply). When LiDAR surface planning is enabled, RidgeCast checks bare-earth
   terrain first before fetching or building 3D LiDAR surfaces; if a
   ground-referenced pair is already ruled out on full-resolution bare-earth
   terrain (for example, by a narrow ridge finer than the coarse pre-screen
   grid), its no-link result is reused directly in the final solve pass so its
   profile does not need to be sampled again, while surface-referenced pairs
   continue into 3D surface preparation.

3. **Full-resolution corridor evaluation and cache storage:** Surviving pairs are
   evaluated on full-resolution terrain profiles (plus land-cover clutter or
   prepared surfaces). Network profiles load already-cached land-cover tiles from
   disk as needed—even after tiles leave the in-memory cache—without starting new
   land-cover downloads; if missing land-cover tiles leave unknown classes along a
   path, RidgeCast still computes and displays the links, while marking the solve
   incomplete so it is not cached in `links/` until those tiles are present (for
   example, after running coverage).

Cache reuse requires matching participating sites, radio settings (including the
modeled receiver noise floors), frequency, SNR cutoff, propagation and clutter
settings, calculation versions, and local source data. Renaming a site or
changing map styling does not invalidate a saved solve, and cache validation never
contacts online providers. Note that cache keys currently track your **entire**
local terrain, land-cover, and enabled LiDAR inventory: preparing or importing
terrain, land cover, or LiDAR in another region will therefore invalidate an
earlier network solve's cache. Each active target or node selection stores its own
cached solve; changing a site's radio settings recalculates solves containing that
site, while single-link profile windows and antenna-height comparisons keep their
own separate caches.

Data changing during a solve (such as background downloads completing mid-run)
displays results for that run without writing an inconsistent cache entry; once
terrain/LiDAR downloads and surface preparation settle, running a subsequent
complete solve writes the reusable cache entry. Missing registered sources,
fallback terrain, unknown clutter classes, failed propagation, incomplete or
memory-limited LiDAR preparation (when RAM limits skip 3D surface preparation), or
cancellation also skip saving to cache. Missing, corrupt, over-limit, or outdated
cache entries trigger a normal recalculation.

In **Settings → Terrain & Geodata Settings → Memory & Disk Budgets** (switch the
**Top Menu Bar** to **Advanced** to reach **Terrain & Geodata Settings**), the
**Links** category shows cache usage and lets you clear or cap it. New
configurations default to a 256 MiB link-cache limit; configurations from earlier
versions without a separate **Links** budget retain unlimited link storage.
Clearing **Links** removes only cached network solves and leaves downloaded
terrain, LiDAR, land cover, coverage caches, and saved network files intact.

## Working offline and benchmark storage

**Settings → Work Offline** (or **Work offline** in **Downloads**) is available
in Basic. It blocks new terrain, land cover, LiDAR, FCC, geocoding, population,
node-source, basemap and regional water requests. A request already inside an
HTTP call can finish. Supported transfers pause at their next checkpoint, and
cached content remains usable.
For operational steps, see [Work offline and manage cached data](../how-to/work-offline-and-manage-caches.md).

LiDAR preparation calibration uses bounded, temporary files on the active cache
volume and preserves production cache entries. It scopes filesystem timings to
the actual volume identity when available; unknown identity is session-only.
See [Benchmark this computer](../how-to/benchmark-this-computer.md#lidar-preparation)
for CPU/GPU selection and the stages included in the preparation timing.

For mirror layouts, egress hostnames, budget semantics, and administration, see
[Data, caches, mirrors, and working offline](../data-and-caching.md).
