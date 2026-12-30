# Data, caches, mirrors, and working offline

*Where RidgeCast's data comes from, where it lands on disk, how much of it there
will be, how the caches are bounded, and how to work without a network - plus how
to publish a population mirror of your own.*

For concise procedures, use
[Work offline and manage cached data](how-to/work-offline-and-manage-caches.md) or
[Acquire constrained WorldPop tiles and publish a mirror](how-to/publish-a-worldpop-mirror.md). This page is the
detailed operator reference behind those tasks.

---

## 1. RidgeCast downloads a great deal

RidgeCast ships with no bundled elevation or basemap tiles. A small worldwide
ocean/lake mask is bundled for [terrain-display water transparency](reference/controls-and-shortcuts.md#terrain-overlay-and-water).
Data used for calculations is fetched on demand and cached locally: elevation, land cover,
LiDAR point clouds, population, basemap tiles, the FCC amateur catalog, and
geocoding results.

No API keys are required for any of the built-in sources. Internet access is
needed only when something is not already cached.

Almost all of it arrives as **rasters** - regular grids of values covering an
area, like a very large image whose pixels are ground heights or land-cover
classes rather than colors. They are big.

A single USGS 3DEP elevation tile - one degree of latitude by one of longitude,
roughly 110 km on a side - is about 400 MB. Constrained WorldPop country COGs
range from a few megabytes to hundreds of megabytes or more. Raw LiDAR point clouds are
the largest thing the application fetches, and a single suburban neighbourhood
can pull a few hundred megabytes of them. Planning for tens of gigabytes is
realistic; one real installation reached 164 GB before cache budgets existed.

## 2. Where things land

For a local project, **Save** writes the network to its selected JSON or YAML
path. Startup opens the most recent surviving local network from **File →
Recent Networks**. If the most recent surviving file is an online working
file, open it explicitly from that menu or **File → Open Network…**.
If no remembered network survives, RidgeCast can load a legacy `network.json`
or `network.yaml` in the current working directory. Back up the saved network at
its actual path and any external files it references.

Online networks use `.ridgecast-online` working files. Publisher and guest
files are kept in the per-user `online-networks` data directory. For a new
administrator file you choose the location. Hover the sync badge below the
map for the actual path. Working files can hold credentials and pending
edits. Store backups of those files privately. See [Reopen the working file](how-to/share-an-online-network.md#reopen-the-working-file).

These settings use the **current working directory**.

| File | Contents |
| --- | --- |
| `terrain_config.json` | Terrain and geodata settings, including registered DEMs |
| `landcover_sources.json` | Registered WorldCover and CLCplus crops and category settings |
| `node_sources.json` | Configured JSON node-source APIs |
| `window_config.json` | Window layout |

The **per-user configuration directory** holds `propagation_config.json`, which
records registered local LiDAR surveys along with the other propagation
settings. The app-data `recovery` directory holds separate snapshots of unsaved
work. For file formats and recovery, see [Files and interchange
formats](reference/files-and-formats.md).

Most large downloads and prepared results use the **selected application cache
root**. The platform locations below apply to a default installation.

| Platform | Cache root (the large one) | Config directory |
| --- | --- | --- |
| **Windows** | `%LOCALAPPDATA%\ridgecast\ridgecast\cache` | `%APPDATA%\ridgecast\ridgecast\config` |
| **macOS** | `~/Library/Caches/com.ridgecast.ridgecast` | `~/Library/Application Support/com.ridgecast.ridgecast` |
| **Linux** | `~/.cache/ridgecast` (or `$XDG_CACHE_HOME`) | `~/.config/ridgecast` (or `$XDG_CONFIG_HOME`) |

**Settings → Terrain & Geodata Settings** displays the active root, including
custom or migrated locations. Switch to **Advanced** at the right end of the
menu bar. In [Custom mode](reference/controls-and-shortcuts.md#interface-mode-basic-advanced-and-experimental),
set **Top Menu Bar** to **Advanced**.

Keep the original DEMs, surveys and categorical crops outside managed cache
paths. Back up their registrations and the files at the recorded backing paths,
including derived survey rasters. RidgeCast restores a registration from the
backing copy. If the copy is lost, re-import the original explicitly. A
[portable project bundle](reference/files-and-formats.md#portable-project-bundles)
can validate and package registered content within its 64 MiB per-entry and
256 MiB total size limits.

The repository's `.gitignore` excludes runtime state, downloaded datasets,
generated networks, and diagnostic artifacts. This is load-bearing for the FCC
data in particular: the downloaded archive, the extracted records, the SQLite
database, and its write-ahead-log files contain **public mailing addresses** and
must not be committed.

### Moving the cache

**Settings → Terrain & Geodata Settings** lets you choose a cache directory, then
press **Apply Cache Folder**. The dialog shows the currently active cache
root. Switch to **Advanced** at the right end of the menu bar, or set
**Top Menu Bar** to **Advanced** in **Custom**.

The switch cancels active downloads after the target cache and registered
rasters are ready. New cache work uses the new root. Registered rasters keep
their recorded paths. Keep the old backing files accessible, or explicitly re-import each
source before removing its backing copy. Verify that each registered source
supplies data immediately after changing the root and again after restarting.
Each installation needs its own writable cache root.

## 3. Where the data comes from

| Data | Sources |
| --- | --- |
| Basemaps | OpenStreetMap, OpenTopoMap, Esri World Imagery |
| Elevation | Default static USGS 3DEP (10 m, US) and Copernicus GLO-30 (global surface elevation). Optional GEDTM30 modeled ground, dynamic USGS 3DEP and legacy Skadi/SRTM `.hgt`. Local DEMs require registration. |
| Land cover | MRLC NLCD 2021 in the contiguous US, 2016 in Alaska and 2001 in Hawaii. Registered crops and automatic ESA WorldCover, Canadian high-Arctic land cover and northern Greenland MODIS fill available gaps. |
| Regional water | OpenFreeMap / OpenMapTiles water polygons from OpenStreetMap; cached land cover can also inform candidate placement, while bundled Natural Earth is a display fallback |
| LiDAR | National and regional point clouds and numerical clutter rasters in the [source catalog](reference/lidar-source-catalog.md), including USGS, NOAA and Microsoft Planetary Computer |
| Population | WorldPop 2020 UN-adjusted constrained country rasters |
| Amateur licenses | FCC ULS bulk amateur archive |
| Geocoding | U.S. Census geocoder, Census TIGERweb county boundaries, and postal-area data |
| Node sources | whatever URLs you configure |

Elevation tiles can contain blank areas even when the tile downloads successfully.
RidgeCast honors each GeoTIFF's NoData marker and tries the next enabled terrain
source there. For example, a USGS tile extending into Canada can contain no
elevation data on the Canadian side, where Copernicus GLO-30 can supply terrain.
See the [elevation source cascade](reference/data-sources-and-caches.md#elevation-source-cascade)
for lookup order, including local DEMs. Existing downloaded tiles can be reused. Completed
coverage retains available results and can offer to enable a disabled dataset;
see [Missing terrain and disabled datasets](reference/data-sources-and-caches.md#missing-terrain-and-disabled-datasets)
for the dialog choices and the Geodata prompt control.

Use of these services is subject to their own availability, attribution,
licensing, and usage policies.

### Egress allowlist

The table lists published starting hosts for built-in desktop sources and
optional online features. A provider can redirect requests or return separate
delivery URLs. Check the active source settings and actual traffic when
building a firewall allowlist. RidgeCast has no telemetry, analytics, crash
reporting or automatic background update check. In-app release checks and
downloads run only when requested through **Help → Check for Updates**.

| Host | For |
| --- | --- |
| `tile.openstreetmap.org`, `a.tile.opentopomap.org`, `b.tile.opentopomap.org`, `c.tile.opentopomap.org`, `services.arcgisonline.com` | basemaps |
| `tiles.openfreemap.org` | regional water polygons |
| `elevation.nationalmap.gov` | optional USGS 3DEP dynamic elevation exports |
| `prd-tnm.s3.amazonaws.com`, `prd-tnm.s3.us-west-2.amazonaws.com` | USGS 3DEP elevation |
| `rockyweb.usgs.gov` | USGS 3DEP elevation (fallback) |
| `copernicus-dem-30m.s3.amazonaws.com`, `copernicus-dem-30m.s3.eu-central-1.amazonaws.com` | Copernicus GLO-30 elevation |
| `opentopography.s3.sdsc.edu` | Copernicus GLO-30 elevation (fallback) |
| `s3.opengeohub.org` | Optional GEDTM30 modeled ground |
| `s3.amazonaws.com` | optional legacy Skadi/SRTM elevation |
| `www.mrlc.gov` | MRLC / NLCD land cover |
| `esa-worldcover.s3.eu-central-1.amazonaws.com` | ESA WorldCover 2021 land-cover crops |
| `datacube-prod-data-public.s3.ca-central-1.amazonaws.com` | Canadian 2020 high-Arctic land-cover classifications |
| `zenodo.org` | Northern Greenland MODIS mosaic |
| `worldpop.ridgecast.org` | population (project mirror) |
| `data.source.coop` | population (WFP / Source Cooperative mirror) |
| Selected LiDAR catalog's discovery and delivery hosts, including USGS, NOAA, Microsoft/Azure, NEON, OpenTopography and state programs | point clouds and numerical clutter rasters |
| `data.fcc.gov` | FCC ULS amateur catalog |
| `www2.census.gov` | Census postal-area index for nearby amateur geocoding |
| `geocoding.geo.census.gov` | Census address Search and nearby batch geocoding |
| `api.github.com`, `github.com` | opt-in release discovery and downloads. Configured GitHub mirrors can also start at `github.com` |

Node sources and mirror templates can name user-supplied endpoints. Confirm
your active mirrors in **Settings → Terrain & Geodata Settings → Mirror
Preferences**, available from an Advanced **Top Menu Bar**, and use the selected
[LiDAR source catalog](reference/lidar-source-catalog.md) entries to identify
their discovery and delivery services.

`worldpop.ridgecast.org` is operated by the RidgeCast project rather than by
WorldPop, and it is first in the order because it is fast and flat-file simple.
It carries no uptime guarantee. If you would rather not depend on it, disable it
and let the WFP / Source Cooperative collection serve instead -
the fallback chain is designed for exactly that.

The basemap endpoints in particular are **shared public services intended for
interactive viewing**. RidgeCast requests tiles for the current view and may
prefetch a small ring just outside it; it does not bulk-download basemaps.
Please do not work around that.

Cached third-party data is not part of this repository and carries its own
license terms - WorldPop, for instance, is CC-BY-4.0 and its attribution must
travel with any copy you redistribute.

## 4. Mirrors and the fallback chain

Switch to **Advanced** at the right end of the menu bar, or set **Top Menu Bar**
to **Advanced** in **Custom**, to open **Settings → Terrain & Geodata Settings →
Mirror Preferences**.

Mirror Preferences includes a **Test** button for each source and a separate test
for the dynamic USGS 3DEP service. Tests fetch fresh samples and stop after the
first valid raster. See [Testing mirrors and sources](reference/data-sources-and-caches.md#testing-mirrors-and-sources)
for sample locations, limits, and result meanings.

The configurable USGS mirrors below serve static ~10 m tiles. The finer target
(3 m by default) uses USGS's dynamic, multi-resolution elevation service, with
no configurable mirror list. Requested pixel spacing and available native
resolution are different: resampling to 3 m does not create finer source detail.

Several data types use a **mirror preference list**. Each entry has a label, a
URL template, and an enabled flag. RidgeCast distributes different terrain tiles
across healthy equivalent mirrors, with more weight for higher entries. A 404
on one terrain mirror can still leave the tile available from another mirror.
See [mirror failover](reference/data-sources-and-caches.md#mirror-failover).

LiDAR uses regional-first acquisition and national fallback in Automatic mode.
In **Use one source only** mode, expand the active provider or inspect a provider
under **Browse other sources**. Open its **Advanced delivery settings** to edit
same-dataset mirrors. Independent objects are distributed across healthy
equivalent backends. EPT tiles prefer less outstanding work and rotate ties;
other assets keep a stable object affinity so concurrent callers still share a
transfer. A source may expose EPT/COPC/LAS point clouds or compiled surface rasters. Each mirror
must serve identical objects and formats from the selected dataset. Byte-range
readers retain their successful endpoint and source validator. AWS bucket aliases
share capacity; independent bandwidth requires independent equivalent mirrors.
General templates accept `{url}` (the canonical URL) or `{path}` (the full
object path); legacy USGS and NOAA retain their documented layouts. Read
[LiDAR source configuration](reference/lidar-source-catalog.md) for discovery,
ground pairing, source identity and cache behavior.

Defaults ship for elevation:

**USGS 3DEP** (template placeholder `{tile}`)

1. AWS us-east-1 (The National Map)
2. USGS delivery host (`rockyweb.usgs.gov`)
3. AWS us-west-2

**Copernicus GLO-30** (placeholders `{cog}`, `{cop30}`)

1. AWS Open Data, us-east-1
2. AWS Open Data, eu-central-1
3. OpenTopography

A placeholder is substituted with the tile identifier before the request is made.
The first 3DEP entry above, with `{tile}` filled in for the tile covering
Seattle, becomes:

```
https://prd-tnm.s3.amazonaws.com/StagedProducts/Elevation/13/TIFF/current/n48w123/USGS_13_n48w123.tif
```

The templates are editable, which is what makes a private or institutional mirror
possible - point one at your own host and keep the rest of the path identical.
Copernicus tiles are named `Copernicus_DSM_COG_10_...`, and some mirrors drop the
`COG_` segment; being able to change the schema is the reason this is
configurable rather than hard-coded.

### One rule that is not configurable: HTTPS only

**A mirror URL that is not `https://` is skipped.** This is deliberate and it is
not a preference. The refusal is written to standard error, so it is visible when
RidgeCast is launched from a terminal and easy to miss when it is launched from a
desktop icon - if a mirror you configured never seems to be used, check its
scheme first.

Mirror content is fed into a parser - and, for the population GitHub layout,
into an archive extractor - without a signed-data guarantee. Some managed crops
carry checks that detect later corruption, and the MODIS source has a pinned
checksum; these do not authenticate every mirrored dataset. A plaintext endpoint
could let an on-path attacker alter data the application uses. RidgeCast rejects
non-HTTPS mirrors at that layer.

Endpoint lists arrive both from the settings UI and from configuration files that
can be shared between people, so nothing guarantees the scheme without this
check. The comparison is case-insensitive, because `HTTPS://` is typed often
enough to matter.

## 5. WorldPop population mirrors

Coverage population, Site Finder population weighting, and ambient-noise density
use WorldPop's **2020 UN-adjusted constrained** country rasters (~100 m,
people per pixel, WGS 84, CC-BY-4.0). Population is restricted to mapped
settlements and country totals are adjusted to UN estimates. The matching files
in `worldpop_tiles/` are named `<iso3>_ppp_2020_UNadj_constrained.tif`.

RidgeCast ships two equivalent sources in this preference order:

| Order | Source | Layout | Multi-part |
| --- | --- | --- | --- |
| 1 | `worldpop.ridgecast.org` | Flat GeoTIFF - `{base}/{iso3}_ppp_2020_UNadj_constrained.tif` | no |
| 2 | [WFP / Source Cooperative](https://source.coop/wfp/wp-pop-icunadj) | Lowercase country directory - `{base}/{iso3}/{iso3}_ppp_2020_UNadj_constrained.tif` | no |

Order, enablement, URL, and expected path layout are editable under
**Settings → Terrain & Geodata Settings → Mirror Preferences** with an
Advanced **Top Menu Bar**.

The Source Cooperative base URL is
`https://data.source.coop/wfp/wp-pop-icunadj`. Its layout is **Source Cooperative
country directory**; both country codes in the path are lowercase. **WorldPop
country directory** remains available for custom hosts with uppercase country
directories. Every layout requests the constrained filename, preserving `UNadj`
case. `RIDGECAST_WORLDPOP_MIRROR` also uses the constrained filename with the
existing uppercase-directory convention (or a flat path for release URLs and
bases ending in `/flat`).

GitHub Releases remains an optional configurable source. With **7z parts**
enabled, RidgeCast fetches `<iso3>_ppp_2020_UNadj_constrained.7z.001`, `.002`,
and later parts, reassembles the archive, and extracts the exact expected TIFF.
All countries, including USA, use this basename. Old unconstrained archives
are not a fallback.

Population rasters are **retained until you clear them manually** - they are not
swept by ordinary cache eviction.

### Upgrading existing installations

Old `*_ppp_2020.tif` cache files are ignored, rather than relabeled or mixed with
constrained data. They remain on disk until removed manually or through **Clear cache… → Population** in **Settings → Terrain & Geodata Settings**. Constrained files can be copied into the `population/` cache while
RidgeCast is closed; the next startup preloads them on a worker.

Saved source order, labels, and enablement remain intact. The former built-in
unconstrained WorldPop upstream URL is automatically changed to the WFP / Source
Cooperative endpoint and layout. A saved GitHub source requests only the new
constrained assets; remove it if it still hosts only legacy archives. Fresh
installations use the two defaults above. Recalculate coverage and
population-weighted site results; the coverage calculation cache version has
changed to prevent reuse of the previous population model.

RidgeCast distributes countries across the built-in mirrors and favors the
higher entry when both are healthy. A country missing from one mirror can still
be available from the other. Custom sources keep their configured positions, and
an existing partial download gets preference within its group of equivalent
mirrors. Inspect **Downloads** for the source actually used. To acquire or
publish additional countries, see
[Acquire constrained WorldPop tiles and publish a mirror](how-to/publish-a-worldpop-mirror.md).

### Interrupted downloads resume

A population download in progress is written to `<iso3>_ppp_2020_UNadj_constrained.tif.tmp` in the
population cache, beside a small `.tmp.source` file recording which URL those
bytes came from. If the transfer is interrupted - you cancel it, the connection
drops, or RidgeCast is closed - the partial is kept and the next attempt
continues from where it stopped with an HTTP range request, so a multi-gigabyte
raster does not start over.

A partial is only ever continued against the exact URL that produced it. Each
mirror serves its own byte stream for the same country, so when the fallback
chain moves to a different source the partial is discarded and the new source
starts from zero.

Resuming needs the host to honour `Range`. If a host returns the whole file when
a range was requested, **Downloads** reports the transfer as unresumable rather
than retrying it from the beginning. Split GitHub archives are re-fetched rather
than resumed. This describes RidgeCast's downloader; the acquisition script
below starts a fresh transfer when rerun.

A download that ends early is now rejected instead of being cached: RidgeCast
compares the bytes received against the length the server declared, so a
truncated raster never lands in the cache looking complete.

The exact rules, for when a download behaves unexpectedly:

- **Sidecar.** `<name>.tmp.source` holds two lines: the URL, then the expected
  whole-file length (empty if the server did not say). A partial with no sidecar,
  with a sidecar naming another URL, or longer than its recorded total is
  discarded and the download starts from zero. The total is read from the
  `Content-Range` header of a `206` response (a `206`'s `Content-Length` counts
  only the slice), or from `Content-Length` otherwise.
- **Already complete.** If the partial's length equals the recorded total, the
  stream is treated as finished and renamed into place without another request.
- **Server rejects the range (HTTP 416).** The partial is deleted and that
  attempt fails; the next attempt starts from zero.
- **Host ignores `Range`.** A `200` answer to a ranged request overwrites the
  partial rather than appending. If that transfer then fails, the source is
  reported unresumable and RidgeCast moves on to the next source instead of
  retrying it.
- **Retries per source.** One source gets up to **12** attempts, but only while
  each failed attempt left more bytes on disk than it started with; the first
  attempt that makes no progress hands over to the next source. A single request
  may last up to 30 minutes before it is abandoned as hung, so a slow
  multi-gigabyte transfer converges across several requests.
- **Cancel and failure.** Canceling keeps the partial. If an attempt ends without
  a usable file, a later calculation can retry the country after a short wait.
  Endpoint cooldowns still apply, including retry timing requested by the
  server. The partial stays on disk for a later attempt.
- **Split archives.** For a GitHub 7z-parts source, parts `.001`, `.002`, ...
  are downloaded until a 404 after the first part, up to **4 GiB** in total.
  RidgeCast joins and extracts them in a scratch directory that it then removes.
  Split archives cannot resume after interruption:
  a failure restarts the archive. An archive entry whose name is absolute or
  contains `..` is refused, and only a file with the exact expected constrained
  name is accepted as the country raster.

### Publishing a mirror for one country

From the repository root, download the constrained country TIFFs, then upload
them to a public flat-file mirror. The download and upload scripts are
[`tools/Download-WorldPop2020.ps1`](../tools/Download-WorldPop2020.ps1) and
[`tools/Upload-CloudflareR2.ps1`](../tools/Upload-CloudflareR2.ps1):

```powershell
.\tools\Download-WorldPop2020.ps1 -Countries CAN, USA, AUS
# Set R2_ACCOUNT_ID, R2_ACCESS_KEY_ID, R2_SECRET_ACCESS_KEY, and R2_BUCKET first.
Get-ChildItem -Path .\worldpop_tiles\*_ppp_2020_UNadj_constrained.tif -File |
    .\tools\Upload-CloudflareR2.ps1 -PassThru
```

The download script defaults to `worldpop_tiles/`; the upload script preserves
each filename as its object key. Keep WorldPop attribution and CC-BY-4.0 terms
with any mirror. See the [acquisition and publishing guide](how-to/publish-a-worldpop-mirror.md)
for credentials, public R2 reads, offline cache installation, optional GitHub
archives, and verification.

## 6. Cache categories and budgets

The cache has eight managed categories. Seven have independent default limits.
Population has no automatic eviction.

| Category | Holds | Default cap |
| --- | --- | --- |
| **Map tiles** | basemap imagery and regional water under `water_vector/` | 2 GiB |
| **Terrain** | elevation rasters (3DEP, GLO-30, legacy HGT) | 20 GiB |
| **Land cover** | NLCD rasters, automatic crops, shared MODIS mosaic and registered categorical copies | 4 GiB |
| **LiDAR surfaces** | derived DSM/DTM products and resolved catalogs | 16 GiB |
| **Point clouds** | raw LiDAR source payloads, cached range blocks and bounded immutable exports/archives | 16 GiB |
| **Coverage** | completed per-node coverage grids | 1 GiB |
| **Links** | completed network link results | 256 MiB |
| **Population** | WorldPop country rasters | uncapped |

The seven clean-profile caps total **59.25 GiB (about 63.6 GB)**. Allow extra
space for population rasters, uncategorized files, and working headroom while
categories are trimmed back to their limits.

Population is exempt on purpose. Re-fetching a 900 MB raster to reclaim a
gigabyte is a poor trade, so those files are removed only when you clear them
yourself. That exemption is enforced in two places - the limit is stripped when
budgets are normalised, and the eviction pass skips the category outright - so it
holds even if a configuration file names a population limit.

Each capped category is trimmed **independently**, and **one category never
evicts another**. The two LiDAR categories are separate for a specific reason:
point clouds are the largest thing downloaded, are shared by every surface that
overlaps them, and are the expensive item to re-fetch, while surfaces are small,
numerous, and cheap to rebuild from a cached cloud. Capping them together would
let a burst of surfaces evict the clouds that make the next surface cheap.

Eviction runs in the background. Recency uses the newest available timestamp
from recorded RidgeCast use, filesystem access or filesystem writes. Files
without a timestamp are treated as recent.

**Clear cache…** operates on the selected category regardless of its size cap.
Clearing **Map tiles** removes downloaded regional water along with basemap
imagery. A **Land cover** cap can evict registered WorldCover and CLCplus copies under
`landcover/local-sources/`, and clearing **Land cover** or **Everything** can
remove those copies even with limits disabled. Files protected by current use
can be skipped. Keep the external categorical crop originals for re-import.

### Local file inventory and LiDAR admission

RidgeCast keeps a rebuildable SQLite file inventory in
`.ridgecast-cache-index-v1.sqlite` beside the `lidar` directory. In-memory file
sizes and shared reservations let LiDAR workers check available storage without
walking the cache after each download. Successful publication, replacement,
invalidation and maintenance deletion update the accounting. A failed or canceled
write releases its reservation; files actively in use remain protected.

The maintenance worker loads and reconciles the inventory and persists small
updates in batches. A missing, corrupt or incompatible inventory is rebuilt from
local files. The first capped download can wait for that initial inventory;
later admission normally uses memory only. Periodic reconciliation detects manual
file changes and other cache writers. Deleting the inventory does not delete data.

### How the defaults are applied - and when they are not

This is subtle and worth stating precisely. There are three states, not two:

- **No cache configuration file exists** - the defaults above are applied.
  Nothing was ever chosen, so nothing was ever enforced, and a cache that only
  grows is not a defensible default.
- **A configuration file exists** - it is honoured exactly as written, including
  categories you deliberately left uncapped. A field missing from a configuration
  you wrote means "no cap", and an upgrade must not start deleting your data
  behind your back.
- **A configuration file exists but is unreadable or malformed** - **no limits
  are enforced at all**, and the desktop shows **Cache limits are disabled**
  with the file location and the read or parse error. A file
  RidgeCast cannot parse is not consent to delete data, so enforcement stays off
  until you fix or replace it.

Choose **Open cache settings** in the warning, or open **Settings → Terrain &
Geodata Settings → Geodata Disk Cache** with an Advanced **Top Menu Bar**. The
load failure remains visible there if you dismiss the startup warning. Back up `cache_budget_config.json` at
the shown location, choose the intended category limits, and finish editing a
limit or choose **Save current budgets**. Enforcement resumes after that save
succeeds. If the save fails, **Settings were not saved** offers **Retry**; check
configuration-directory permissions and free space first. You can also repair
the file while RidgeCast is closed and restart. The diagnostic is written to
standard error for headless and terminal-launched sessions.

**The file is written only when you save budgets in Settings → Terrain &
Geodata Settings.** It is not created on first run. Until you have saved once, your
install is in the first state, and a future release that changes the suggested
defaults would change your enforced caps with it. Saving once pins them.

**Settings → Terrain & Geodata Settings** measures every category and lets you
change or remove any limit.

Files in the cache folder that belong to **no** category - the amateur license
database, for instance - are measured and shown but **never deleted
automatically**.

### Compaction

**Compact** tests cached elevation rasters in **Terrain** and TIFFs in **LiDAR
surfaces** for compression savings. The savings depend on the input. Terrain
tiles are also tested on arrival and keep their original encoding unless
compression saves at least 10%. A file in current use can be skipped. See
[Terrain blocks, circles and profiles](reference/terrain-subtile-access.md)
for how outer compression affects selective terrain reads.

## 7. Working offline

- **Work Offline** is available in Basic through **Settings** and **Downloads**.
  It blocks new data requests for terrain, land cover, LiDAR, population, FCC,
  Census geocoding, node sources, basemaps and regional water. The in-app update
  check and update download also require online mode.
- **Requests already inside HTTP can finish.** Supported transfers pause at
  their next checkpoint and resume on return to online mode. The **Downloads**
  window shows registered transfers. Browser links use the browser's settings.
- **Cached data stays fully available.** Calculations that need nothing new run
  normally.
- **Online working files stay available.** You can open the saved sites and
  complete edits offline if you have edit access. Shared edits sync after
  RidgeCast can reach the host again.
- **Basemap tiles load from disk** in the background, including after a restart.
  Already-drawn coarser tiles can fill gaps as you zoom.
- **Areas never downloaded are left blank** until downloads are re-enabled.

If the map, overlay or basemap is unexpectedly blank, check whether Work Offline
is on and whether the required data was downloaded.

## 8. The Downloads window

The Downloads window shows active work with per-file download rates (MB/s), total
network utilisation, and expandable URIs with copy and open controls. It provides
pause, cancel, retry, and the offline toggle.

Expand **Source results (this session)** for observed delivery rates and recent
outcomes by dataset and endpoint. Use **Copy source details** to copy a summary
without full request URLs. See [source results in Downloads](reference/data-sources-and-caches.md#source-results-in-downloads).

LiDAR discovery shows when RidgeCast is querying a provider inventory and how many
file headers it has checked when the inventory lacks tile footprints. Once the
calculation has a download list, a single row tracks the missing tiles and byte
ranges across the calculation. It shows how many are ready, pending, or unavailable,
alongside the bytes transferred. The status bar shows how many LiDAR items are
pending, including work in progress. You can follow the tile count even when the
provider cannot supply a total byte size or ETA.

Independent point-cloud files can download in parallel. LiDAR transfers share a
limit of four active HTTP requests and two per provider group. The USGS S3 URL
aliases share one group. An EPT tile makes at most three attempts
within a 45-second budget, with backoff for transient connection, HTTP 429 and
server errors. Unhealthy endpoints temporarily cool down so later tiles can try
another configured endpoint. A missing object, cancellation, offline refusal or
resource limit is not retried as a transient server error. Different surveys keep
their own identities; aliases do not establish independent copies of the data.

Two things about it are more useful than they sound:

- **Each entry names what asked for it**, by node name - a specific node's
  coverage, a node's radial proximity blob, or the corridor between two named nodes.
  LiDAR downloads explicitly distinguish whether point-cloud data was requested for
  a narrow **link corridor** (e.g. evaluating a link between two nodes) versus a 360°
  **proximity blob** (evaluating clutter around a node for coverage calculations).
- **Show on map** centers and zooms on the thing that caused it: the two ends of
  a link corridor, every link of a node, or the downloaded tile itself, with the
  downloaded area outlined until you click elsewhere.

## 9. Privacy

Downloaded or queried data **may disclose the geographic area you are studying**
to the selected public providers. Every terrain tile, land-cover request, LiDAR
corridor, basemap tile, and geocoder batch is an observable request for a
specific place at a specific time.

If that matters for your work, the options are to prefetch an area in advance and
then work offline, or to run mirrors you control (§4–§5).

FCC records contain **public mailing addresses**. When you choose **Find hams
in current view** online, RidgeCast can fetch the public Census postal-area
index and send selected licensees' street, city, state, ZIP and local row ID to
the Census batch geocoder. Viewport, margin and license filters select those
addresses. When you submit a single-line street address or city search online
in **Auto** or **Address**, RidgeCast sends that text to the U.S. Census
geocoder. When you search an uncached county online in **Auto** or **Counties**,
RidgeCast queries the U.S. Census TIGERweb boundary service once and caches the
polygon locally in `amateur.sqlite`. Callsign or name matching uses the local
FCC catalog, and Find sends uncached street addresses among the first five
results to the Census geocoder when online. Coordinates, mountain peaks, and
state- or ZIP-only searches use local data. See [Use FCC amateur-license
data](how-to/use-fcc-amateur-data.md#requests-and-privacy).

## 10. Cache troubleshooting

These Settings paths require an Advanced **Top Menu Bar**. Switch to **Advanced**
at the right end of the menu bar, or set the menu bar level in **Custom**.

**"The cache is on the wrong disk."** Open **Settings → Terrain & Geodata Settings**, choose a
cache directory, then select **Apply Cache Folder** beside the path.

**"The cache has grown very large."** Check each category's measured size in
**Settings → Terrain & Geodata Settings** (**Geodata Disk Cache**). If you have a configuration file with categories left
uncapped, they are uncapped on purpose (§6) - set limits explicitly. Run
**Compact** once if the data predates automatic compression.

**"LiDAR surfaces cached by a much earlier version are not reused."** Surfaces
are now stored as a height above ground rather than as a pair of elevation
rasters, which is about eight times smaller. Directories in the old layout are
ignored and rebuilt from the point clouds, which stay cached - so **no LiDAR is
downloaded again**. The superseded files are removed by the ordinary cache sweep.

**"A calculation appears to wait."** Terrain and land cover must be available
before full propagation can finish. Hover the **Links** or **Coverage**
meter in the status bar, or click it to open **Calculation Progress**, to see
whether a run is checking local data, waiting for downloads, preparing
profiles, or calculating RF, and which step it is actually in.

---

## Where else to look

- **[RidgeCast documentation](README.md)** - tutorials, operational guides, and
  reference pages for the features these caches support.
- **[Clutter, LiDAR, and canopy density](concepts/clutter-and-lidar.md)** - why
  point clouds are the largest download, and the two gates that decide how much
  of one is worth fetching.
- **[Coverage maps](concepts/coverage.md)** - how the coverage grid cache is keyed
  and invalidated (its 1 GiB disk budget is managed under **Geodata Disk Cache** above).
- **[Work offline and manage cached data](how-to/work-offline-and-manage-caches.md)** - step-by-step workflows for **Tools → Prepare Data for Offline Calculations…** and **Layers → Data preparation → Prepare Offline Area…**.
- **[`SECURITY.md`](../SECURITY.md)** and
  **[`docs/security/THREAT_MODEL.md`](security/THREAT_MODEL.md)** - the full
  threat model behind the HTTPS-only rule and the input-validation policy.
