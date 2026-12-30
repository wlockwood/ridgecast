# Files and interchange formats

## Project and configuration files

Use **File → Open Shared Network…** for an
[online invitation](../how-to/share-an-online-network.md). A working file
keeps the invitation or admin credential for that network. The host-wide
publisher token is stored separately in your operating system's credential
store when available. Use **File → Open Network…**
to reopen a `.ridgecast-online` file and verify its host. **Export Local
Copy…** writes a standalone JSON or YAML project without credentials.

Local JSON and YAML network saves can include a versioned [partial link-result cache](../concepts/link-result-cache.md).
Passing calculations, below-margin calculations, and pruning reasons remain
distinct; missing directions are unknown. Matching partial caches resume on open.

The window title shows the RidgeCast version and the current network's filename,
for example `RidgeCast 0.1.0 — hilltop.yaml`. It updates after a successful load
(including the default network loaded at startup) or **Save As…**. A new
network shows `Untitled` until its first successful save. An appended `*` means
the current document has unsaved changes. The status bar reports explicit saves
and recovery snapshots separately.

**Save** writes YAML for `.ridgecast`, `.yaml` and `.yml`, or JSON for `.json`; an untitled network's
first Save asks for a location. **Save As…** selects another destination.
RidgeCast compares the file contents with the last loaded or saved revision
before replacing an open project. **Reload**, **Save Copy**, and **Overwrite**
resolve a changed or missing file. A small adjacent `.ridgecast.lock` file
coordinates writes across RidgeCast processes and can remain after a save.
Background recovery writes separate snapshots and does not update project files.

### Named build alternatives

Local JSON and YAML, recovery records and project bundles retain
[`config.alternatives`](../how-to/create-and-configure-a-network.md#save-and-review-build-alternatives).
Older projects open with an empty list. Each schema 1 record stores a
project-local ID, name, reasons, SHA-256 baseline and up to 12 edits. A change
stores the site ID with expected and proposed values. An addition stores a
proposed repeater with a temporary key. Review shows its assigned project ID.
There can be up to 32 alternatives and two additions per alternative. Names
and notes are limited to 120 and 2,048 UTF-8 bytes respectively. Each proposed
repeater must fit in 64 KiB of compact JSON. Unsupported versions, duplicate
IDs and malformed changes prevent opening or overwriting a project.

The reader checks encoded size and nesting before decoding a catalog. Each
edit can use up to 512 KiB on disk, each alternative 2 MiB and the catalog
16 MiB, including formatting. Individual JSON strings within the catalog
can use up to 64 KiB between quotes, including escapes. For YAML, use
literal keys and mappings for the project and config, and write the catalog
without aliases. Both flow and block forms work. The YAML scanner limits
additional input per catalog token to 64 KiB. The reader also limits parsing
events (scalars and collection starts and ends) to 32,768 per edit, 69,632
per alternative and 131,072 per catalog.

These files also have document limits, even when the project contains no
alternatives. JSON supports 127 nested arrays and objects. Recovery uses
one of those levels for its wrapper around both network states. YAML
supports 128 levels and limits additional scanner input to 64 KiB when
reading a project or config key, including preceding comments. If a long
extension key exceeds that limit, shorten it or use JSON. JSON preserves
long extension keys outside the catalog. A failed check leaves the prior
project or recovery snapshot in place.

The baseline uses stable site IDs and authored radio, system, group and
analysis inputs. It excludes alternative records, the ID allocator, computed
links, map styling, node visibility and current selection. Calculations,
grids and verification reports stay outside the catalog. A decision sheet
uses `decision_schema` 1 and lists omissions. A null `verified` value means
there was no matching selected Full CPU result at export. Check
`verification_status` for unavailable or historical evidence. Verified
differences require the same authored baseline, reviewed network, original
Full CPU settings, source identities and calculation receipts.

### Workspace and startup files

For a source build, make one project directory, open a terminal there, and run
`cargo run --release --manifest-path /path/to/ridgecast/Cargo.toml`. The running
application then reads its configuration and any legacy default project files
from that directory. At startup, RidgeCast reopens the most recent network from
**File → Recent Networks** that still exists on disk. If that file cannot be
read, startup reports the error rather than opening a different network. Only
when no remembered network survives does RidgeCast fall back to the newest valid
`network.json` or `network.yaml` in the working directory, trying the other file
if the newer one is unreadable. These legacy files are no longer written
automatically after edits.
**File → Open Network…** opens a chosen network file; it does not by itself move the
application's working directory.

| File | Contents |
| --- | --- |
| `.ridgecast` / `.json` / `.yaml` / `.yml` network file | Authored nodes, systems, and project network state, including coverage range, resolution, selection, Test Node, and display settings. Saving also stores the calculated links. Opening reuses them when nodes, radio, propagation and noise settings still match what they were calculated for (the status line says **Reused links saved with this network**); otherwise links are recalculated. Use **Analysis → Recalculate → All Links** (in Basic, **Settings → Recalculate All Links & Coverage**) to refresh them against newly downloaded terrain or LiDAR. Node groups are saved as a network-level `groups` map (group ID to `name` and optional `color`), and each node lists the IDs of its groups in `groups`. Custom attributes imported or entered on a node are saved as a text-to-text `attributes` map. All three are optional, so networks saved before these fields existed still open. Numeric coverage grids are stored separately in the local cache. Openable with **File → Open Network…** and mergeable with **File → Import → Merge Network…**. Legacy defaults are named `network.json` and `network.yaml`. Files larger than 256 MiB are refused. |
| `.ridgecast-online` working file | Versioned JSON with the HTTPS host, network ID, downloaded network and server revisions, current local project, and any unconfirmed sync request or unresolved conflict draft. The file can record when host data last loaded. Coverage grids use the local cache. Guest and admin files contain their network-scoped credential in plain text. Keep the file private. An admin file created during publishing also keeps the reviewed sites while creation is pending. Publisher tokens are stored separately by HTTPS host. Copies of publisher working files at other locations open locally. Older credential-only admin files upgrade on their first successful connection. |
| `terrain_config.json` | Terrain and geodata-source configuration |
| `landcover_sources.json` | Registered categorical land-cover crops, including ESA WorldCover 2021 v200 and Copernicus CLCplus, and their settings |
| `.rccov` | [Portable coverage](#portable-coverage) with per-radio margins, unknown directions and calculation inputs for desktop and MCP |
| `node_sources.json` | Configured JSON node-source APIs |
| `window_config.json` | Window layout |
| `interface_preferences.json` | The **Basic**, **Advanced**, **Experimental**, or **Custom** interface mode. In Custom mode, a `surface_overrides` map stores per-window levels (for example `"menu_bar": "advanced"`); a missing entry means Basic. Set these levels in **Application Preferences → Interface mode → Window and panel levels**. An unreadable file is ignored and the defaults apply. See [Controls and shortcuts](controls-and-shortcuts.md#interface-mode-basic-advanced-and-experimental). |

Use a dedicated working directory if you want separate geodata, node-source,
and window settings for a project. Open and save ordinary project files from
any writable directory. The app's working directory stays the same.

Serialized configuration is designed to remain backward compatible. A current
save can nevertheless contain fields that an older RidgeCast version does not
understand, so keep a backup before moving a project back to an earlier build.

For a portable backup, copy the network file and the configuration files you
need from the application's working directory, which may differ from the network
file's folder. Embedded vector layers are included automatically inside the network file; for a layer stored as an
external reference, copy that source file too. Numeric coverage grids live in
the local cache and are optional: omit them for a small backup, or preserve the
cache separately when reproducing completed calculations matters.

### Portable coverage

In **Coverage → Results**, use **Save .rccov…** after a full two-way
calculation. Choose an unused filename. Saving stops if the destination
already exists or another writer creates it during the save.
Share the archive only with trusted analysts. It can reveal
site names, IDs, locations, propagation settings and source paths. For a
public map, use the aggregate HTML export instead.

**Open .rccov…** shows a separate read-only result. Choose a cell and a
recorded path to inspect its transmit and receive margins. **Unknown**
means a direction could not be evaluated. Opening or closing the archive
leaves the active map and analysis inputs alone.

- **Current** means the network, radio settings, participating radios,
  cutoff, grid and data passed the checks for a two-way summary. Match
  the original selection and coverage settings to reproduce the check.
  Changes to opacity, blur or blend mode leave the calculation valid.
- **Historical** preserves the recorded values for inspection. This includes
  older files without sufficient evidence, partial radio selections and
  files calculated against different inputs. Recalculate to use current data.
- RidgeCast rejects a damaged, unsupported or oversized file and keeps
  the previous result. Canceling a save preserves the destination.

The [MCP archive commands](mcp-server.md#durable-retained-coverage) read
and write the same `RCCOV001` format. Limits are 256 MiB on disk, 1 GiB
expanded, 2,000,000 cells and 4,096 radios. The machine-local `.rcov` cache
uses `RCCOV002` and cannot be opened as a portable archive.

### Measured antenna cuts

Choose **Experimental** mode and **Import measured cuts (experimental)…** in a node or system
antenna editor. Select one UTF-8 text file using the corresponding extension.
For [assignment and aim](nodes-and-systems.md#optional-vertical-response-and-measured-cuts),
check the imported cut against the manufacturer's plot. Rated gain, frequency,
phase and mechanical rotation are separate from the imported relative gain.

- [Planet MSI](https://www.wireless-planning.com/_files/ugd/a28c8d_5c661d8ac0e44f87a940b0c513e5b9b2.pdf?index=true#page=36)
  (`.msi`, `.pln`) requires HORIZONTAL and VERTICAL sections, each with
  a count followed by angle and nonnegative attenuation pairs. Use 0 to
  under 360 degrees, clockwise from the front, positive down in the
  vertical plane. RidgeCast reverses the vertical sign and negates attenuation.
- [Radio Mobile](https://www.gbppr.net/splat/rmw/Radio-Mobile-Operating-Guide.pdf#page=55)
  (`.ant`) takes one relative gain per line from −300 to 0 dB. Supply
  360 clockwise degrees starting forward, then 180, 181 or 360 vertical
  values starting overhead and descending one degree per line.
- [NSMA WG16.99.050](https://www.nsma.org/wp-content/uploads/wg1699050.pdf#page=24)
  (`.adf`, also used for [EDX conversion](https://edxwireless.atlassian.net/wiki/spaces/EWKB/pages/1653571599/Antenna%2BPattern%2BConversion%2B.ADF%2Bto%2BEDX.PAT))
  supports a single frequency with one co-polar AZ/EL or H/V set, ordered
  angle and signed dB magnitude rows, optional phase, sample counts and
  ENDFIL. Use positive elevation above horizontal. Split multi-band and
  multi-polarization exports before import. Native EDX PAT files require conversion.
- CSV (`.csv`) uses the following exact header and cut names.

```csv
cut,angle_deg,relative_gain_db
azimuth,0,0
azimuth,90,-6
azimuth,180,-30
azimuth,270,-6
elevation,-10,-12
elevation,0,0
elevation,10,-12
```

Limit: 1 MiB and 4096 samples per cut. Azimuth needs three unique angles;
elevation, when present, needs two. Angles/gains must be finite; raw gain lies
in −300..100 dB. Each cut's peak is subtracted on import; normalized gain must
remain in −300..0 dB. Azimuth accepts −180..360 degrees and wraps to [0,360);
do not supply both 0 and 360 or other duplicate equivalent angles. Elevation
accepts −180..180 degrees. Samples are sorted. Linear interpolation in dB joins
azimuth across north; elevation holds the nearest endpoint outside its span.
Use cuts covering elevations of interest. Embedded normalized samples and
name round-trip in node/system profiles; the original file is unnecessary on reopen.

### Performance log

RidgeCast appends one line to `performance-log.jsonl` in its application
configuration folder for each network link solve, full coverage run, and Site
Finder scan, whether it finished, failed, or was canceled. Open the folder with
**Settings → Application Preferences → Open performance log folder**. Coverage
previews drawn while panning are not logged.

Each line is a JSON object with:

- `task`, `started` (UTC), `duration_s`, `outcome` (`finished`, `failed`, or
  `canceled`), and `app_version`.
- `phases_s`: seconds spent in each step a link solve reports, such as
  `PlanningLinks`, `FetchingLidar`, `BuildingSurfaces`,
  `PreparingLinkProfiles`, and `SolvingLinks`. A step marked `skipped` was not
  needed, for example after links were reused.
- `details`: what the task was and what it reused. Link solves record `nodes`,
  `pairs`, `links`, `lidar_tiles_fetched`, and `links_from`
  (`saved_with_network`, `link_cache`, or `solved`). Coverage runs record
  `nodes`, `nodes_from_cache`, `nodes_solved`, and `cells`. Site Finder records
  `evaluated_cells`, `total_cells`, and `candidates`.
- `process_cache_activity`: terrain tiles decoded from disk and the time that
  took, and LiDAR surfaces served from memory, from disk, by a larger cached
  area, or newly built. These counts cover the whole application while the task
  ran, so tasks running at the same time share them.

The log rotates at 10 MB into `performance-log.1.jsonl`, replacing the previous
one. Deleting either file is safe.

### Recovery snapshots

Unsaved work is captured independently for each document in RidgeCast's local
application-data `recovery` directory. On Windows this is normally
`%LOCALAPPDATA%\ridgecast\ridgecast\data\recovery`; if an application-data
directory cannot be determined, RidgeCast uses `ridgecast-recovery` under the
system temporary directory. This storage is separate from the working directory
and the geodata cache.

Each `<document-id>.json` record uses recovery format version 1 and contains the
document identifier, original project path (or none for an untitled network),
capture timestamp, authored state, and last saved state when available. It can
also preserve partial link-result evidence for reuse when inputs match; see
[Partial link results](../concepts/link-result-cache.md#saving-interruption-and-recovery).
It does not preserve the calculated link graph, numeric coverage grids, or undo
history.
Successful Save clears recovery once authored state and local link evidence match
the captured save; edits or link results arriving during the save can remain
eligible for recovery. A completed document
replacement or normal close removes that document's recovery snapshot.

RidgeCast uses a separate `<document-id>.lock` file to protect each open
snapshot across windows. Leave these files in place. An empty lock file can
remain after closing a document. It holds no network data and its presence
alone does not mean a document is open.

At startup, **Recover Unsaved Work** lists valid snapshots that other windows
have released. **Recover**
opens unsaved work without writing the original project, **Discard Recovery**
deletes the selected snapshot, and **Later** retains it. The File menu reopens
the list. Unreadable or unsupported records are retained and reported in a
warning. See [saving and recovery](../how-to/create-and-configure-a-network.md#save-and-recover-your-work)
for the workflow and [troubleshooting](../how-to/troubleshoot.md#unsaved-work-needs-recovery)
for recovery failures.

## Portable project bundles

**File → Export → Project Bundle…** is available in Basic and Advanced.
Use **Advanced** to restore an archive with **File → Open Project Bundle…**.

**File → Export → Project Bundle…** writes a versioned `.rcbundle` ZIP containing
`manifest.json`, the native `network.json`, embedded vector geometry, and
 referenced vector source files under `layers/`, and registered local DEM,
 categorical land-cover crops (including WorldCover and CLCplus), DSM/DTM and
 derived height files under `sources/`. It captures the
 live propagation, Site Finder radios/settings, categorical settings, and terrain
 model/source assumptions. A missing referenced layer or invalid local content
fails the export and preserves the previous archive. Download and numeric
caches are excluded; prepare the needed terrain/population data separately for
an offline recalculation.

Choose **File → Open Project Bundle…**, select an archive, and choose
its destination parent folder. RidgeCast extracts into a new `<bundle>-project`
directory and validates the version, size limits, and layer references before
opening it. It refuses an existing destination, traversal, absolute archive
paths, symlinks, duplicate entries, unsupported versions, and missing sources.
Canceling cleans temporary extraction files. Once validation finishes, the
extracted files remain available even if you keep the current document.
The extracted `network.json` locates its coverage workspace’s categorical
rasters in the adjacent `sources/` folder. Opening that project later uses
the extracted copies even when the exporting machine’s source cache is gone.

The import dialog offers **Adopt the project's propagation, Site Finder, and
terrain assumptions**. Adoption is an explicit choice and invalidates active
calculation jobs. It keeps the application's cache roots, cache budgets,
download limits, Work Offline policy, and display preferences. Opening the
network follows the same **Save / Discard Changes / Cancel** protection as ordinary Open.
Plain JSON/YAML networks remain supported.

## Network import

| Format | Use |
| --- | --- |
| RidgeCast JSON/YAML | Native network load and save |
| Radio Mobile CSV set | Imports matching `_Unit.csv`, `_System.csv`, and `_NetData.csv` files |
| Configured JSON node source | Imports nodes from a user-configured HTTP data source |
| Legacy site list | **File → Import → Legacy Site List…** reads comma-separated `name,latitude,longitude` rows as node locations, using decimal degrees. Extra columns are ignored; malformed locations are skipped. |
| Legacy BIL terrain | Imports legacy terrain data |

## Waev observation import

In Experimental mode, use **Analysis → Waev Comparison (experimental)…** to open a local JSON export
with the format `waev-rf-dataset/1`. Waev node IDs are the first eight bytes of
the station public key written as 16 hexadecimal characters. The export can
include directional signal readings and daily heartbeat noise summaries for
observers. A link record naming an unknown station or with an unreadable
channel, a direction whose two ends report different readings, or an
unreadable noise series is skipped. The rest of the file still loads, and the
window shows how many records were skipped. See [Compare Waev observations](../how-to/compare-waev-observations.md)
for map previews, conversion into network nodes, station matching and comparison limits.

## Vector-overlay import

RidgeCast imports KML, KMZ, GeoJSON, and GPX reference layers. Layers can be
embedded in the project or retained as external file references. GeoJSON and KML
coordinates outside geographic bounds are treated as possible EPSG:3857 Web
Mercator coordinates and unprojected when valid.

Map display geometry is prepared in the background and reused for an unchanged
view. Dense views simplify subpixel segments and limit visible detail; zoom in
when the map displays the dense-overlay notice. This does not alter imported,
saved or exported geometry. Point labels are shortened for display only.

An external reference on a network share, such as `\\server\share\roads.kml`,
is not read when the network opens. Opening a file on a share sends your Windows
credentials to whoever runs that server, and a shared network file could name
any server. The layer stays in the network and shows the reason as its load
error. Map the share to a drive letter, or embed the layer, to use it.

## GIS export

| Format | Output |
| --- | --- |
| KML | Nodes, links, coverage, and optional vector overlays for compatible GIS tools |
| KMZ | Compressed KML package with a `Vector Overlays` folder when overlays are included |
| GeoJSON | Vector features and RF attributes; included overlays are written to a separate `{base}_layers.geojson` file |
| GeoTIFF | Coverage **Color Categories (Default)** or retained **Fade Margin (dB)** |
| CSV | Calculated link table |
| PNG | Coverage or Site Finder image output, depending on the export command |
| GIF | Animated transmitter coverage at successive antenna heights from **File → Export → Analysis Results → Height Study GIF…** |
| HTML (height study) | One self-contained page of coverage maps and figures by antenna height from **File → Export → Analysis Results → Height Study Web Page…** |
| JSON | Site Finder results |
| CSV / GeoJSON candidate points | Ranked Site Finder base/refinement results with sampled origins and immutable scan provenance; full, top-10, or selected scope |

**File → Export → Repeaters to CHIRP CSV…** writes enabled repeater records
as subscriber memories. [Review digital code and offset conventions](../how-to/coordinate-repeaters.md#export-to-chirp).

**File → Export → Links to CSV…** writes one row per directed link. Its columns
are `source_id`, `target_id`, `path_loss_db`, `snr_db`, `rsl_dbm`, `receiver_noise`,
and `provenance`. The last two columns contain JSON (`null` for absent noise
metadata), quoted as CSV fields. A complete file is staged before replacing the
destination. The desktop and MCP link exports use the same format.

Every coverage GeoTIFF embeds WGS84 (EPSG:4326), a north-up pixel transform and
PixelIsArea registration, and is written with a matching `{base}_coverage.tfw`
ESRI world file. The raster remains geographically placed without its sidecar;
the sidecar describes the same top-left pixel center. Numeric NoData is `-9999`
with an explicit TIFF tag; unavailable color pixels are transparent.
The legacy `SnrDb` format identifier stores retained fade margins in dB.
Absolute received-power export is unavailable because coverage cells retain
fade margin.
KML/KMZ link features use SNR quality colors. Node and link features
include RF and location properties appropriate to the format.

### GIS export staging and rollback

A GIS export writes several files (for example `{base}.kml`,
`{base}_coverage.geojson`, `{base}_network.geojson`, `{base}_layers.geojson`,
`{base}_coverage.tif` and `{base}_coverage.tfw`). It runs in two phases so a
failure or **Cancel export** never leaves a half-written set:

1. **Stage.** Every file is written into a hidden `.ridgecast-gis-*` directory
   created inside the output folder. Cancel, an error, or a full disk here
   leaves every destination file exactly as it was, and the staging directory is
   removed.
2. **Publish.** Files are then copied over their destinations one at a time. Before
   each file replaces an existing one, the old file is copied to a backup inside
   the staging directory, and each file is written through a temporary name and
   renamed into place. If any publish fails or is canceled, the files already
   published are restored from their backups in reverse order, and files that did
   not exist before are deleted. If restoring itself fails, the error lists which
   files could not be restored.

`base_filename` must be a bare name without a path separator or colon. A
GeoTIFF-only export requires coverage cells. When you also choose KML, KMZ or
GeoJSON, those formats can be written without coverage and the result lists the
skipped GeoTIFF.

### How a GeoTIFF rasterizes hexagonal cells

Coverage is stored as hexagonal cells, but a GeoTIFF is a rectangular grid, so
the export resamples:

- The raster is always **512 by 512 pixels**, stretched over the bounding box of
  all cells in latitude and longitude. A pixel therefore covers the box's width
  divided by 512 in longitude and its height divided by 512 in latitude; pixels
  are not square on the ground, and a large coverage area gets coarser pixels than
  a small one. A single-point extent uses 0.0001 degree pixels.
- A pixel takes a cell's value when the pixel's **center lies inside the cell's
  hexagon** (an even-odd point-in-polygon test), so neighbouring hexagons claim
  disjoint pixels and the zigzag hexagon edges are approximated at pixel
  resolution; they are not drawn as rectangles. A hexagon smaller than a pixel
  contains no pixel center and instead claims the single pixel under its
  centroid, so no cell disappears from a coarse export. Where cells overlap a
  pixel, the later cell in the coverage list wins.
- Cells with no polygon, or whose terrain was unavailable offline, are left
  empty. Pixels outside every cell stay transparent (color mode) or `-9999`
  (numeric modes). In the numeric mode a cell with a non-finite signal is also
  left empty.
- The color mode stores the on-map RGBA color of each cell. The numeric mode
  stores the cell's fade margin in dB as a 32-bit float. The extent must be a
  valid WGS 84 range, or the export fails.

Because of this resampling, treat a GeoTIFF as a picture of the coverage, not as
a measurement at each pixel: a pixel's value is that of the nearest-covering
cell, and cell boundaries can shift by up to a pixel.

See [Import vector overlays and export GIS data](../how-to/import-overlays-and-export-gis.md).


## Version 1.0 interchange

The string `schema_version` identifies the data contract independently
of the application release. Files are upgraded in memory. Save a copy
to write 1.0 and retain the original for older readers.

| Input | Migration on read |
| --- | --- |
| 0.4.0 or earlier untagged networks | Restore defaults for missing groups, planning fields and single radios. Legacy string IDs are remapped together with their links. |
| 0.5.0 or untagged grouped networks | Keep groups, node attributes and system overrides. Missing radio settings inherit the project frequency. |
| 1.0 | Preserve site keys and per-radio settings. Unsupported schema tags fail before installation. |

The checked-in JSON Schemas in `resources/schemas/` use draft 2020-12.
Validate new writes against the corresponding schema. Older inputs can
omit the tag. Explicit strings `0.4.0` and `0.5.0` also load. The engine
checks cross-references, finite values, data limits and archive integrity
separately. Extra JSON-compatible fields at project, configuration and
node level survive a local save. Do not rely on unknown fields inside
typed subrecords, imports into another network or newly computed results.
Keep custom node columns in `attributes`.

| Schema filename | Payload |
| --- | --- |
| `project-1.0.schema.json` | JSON or the decoded YAML mapping in a project, including .ridgecast |
| `bundle-1.0.schema.json` | manifest.json inside a version 1 .rcbundle ZIP |
| `coverage-1.0.schema.json` | JSON after checking the .rccov header and decoding the Zstandard payload |
| `site-finder-1.0.schema.json` | Saved Site Finder session, including its numeric results version |
| `optimization-1.0.schema.json` | Portfolio report with candidate locations and site contributions |

Regenerate with `python tools/generate-schemas.py` or verify the checked-in
copies with `python tools/generate-schemas.py --check`. The
[Python extension](../how-to/python-planning.md) uses the same loaders.
