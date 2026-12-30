# Import vector overlays and export GIS data

**File → Export → GIS Data…** is available in Basic and Advanced. Use
**Advanced** to import reference overlays with
**File → Import → Vector Overlays (KML, GeoJSON, GPX)…**.

## Import reference overlays

Before importing, reproject data to WGS 84 geographic coordinates (EPSG:4326)
with longitude first and latitude second, expressed in decimal degrees. RidgeCast
can recognize some out-of-range Web Mercator (EPSG:3857) coordinates and convert
them, but that fallback is not a replacement for checking the layer's CRS and
placement in your GIS.
Automatic conversion is a fallback for some out-of-range coordinates, not a
general CRS detector. A wrong or mixed CRS may import in the wrong place.

1. Choose **File → Import → Vector Overlays (KML, GeoJSON, GPX)…**.
2. Select one or more KML, KMZ, GeoJSON, or GPX files.
3. If **Import route lines** opens, [choose the lines](#choose-route-lines)
   and click **Import**. Open **Vector Layers** in the **Layers** drawer.
4. Confirm the layer appears at the expected location on the map, then set
   visibility, stroke color, stroke width, and fill color. If placement is
   wrong, reproject the source in your GIS and import it again.
5. Choose whether the geometry is embedded in the project or referenced by its
   external path.

Embed a small layer when the project must travel as one file. Keep a reference
when the source layer is large or maintained elsewhere; copy that external file
alongside any project backup or share, and repair the reference if it moves.

Layers retain their source path when you switch **Embed in Project** on and
off; click the trash icon (**🗑**) next to a layer to remove it. Embedded geometry, name, visibility, outline/fill colors, and stroke width
travel in the native network file. References within the project's directory
are saved relative to that file, so moving the whole directory preserves them.
Opening another network replaces the layer list; a new network starts empty.

A missing reference remains listed with an error. Choose **Relink source…** in
**Vector Layers** and select its new file. Relinking keeps the layer's name,
style, and visibility. Import and relink run in the background; **Cancel layer
import** stops them. Inputs are limited to 64 files per import, 50 MiB per file,
and 100,000 features per layer. Layer changes participate in Undo/Redo.

Polygon holes (GeoJSON interior rings, KML `innerBoundaryIs`) are read and kept
with the layer, and written back out by GeoJSON export. The map currently draws
each polygon's outer ring only, so a hole is not cut out of the on-screen fill.

### Choose route lines

Leave **All lines** selected to keep the whole layer. To isolate part of a
recording, choose its named track and then a segment. **All segments** keeps
the breaks between them. A GPX planned route appears separately from recorded
tracks. Points, including waypoints, and polygons stay in the layer whatever
you choose. **Cancel** discards the entire import.

Lines connect supplied points directly. RidgeCast does not follow roads or
infer speed or elevation. It splits lines at the date line for display.
Consecutive repeated positions draw once, while the original samples keep
their times and elevations when supplied. Embedded projects include these
records, so check them before sharing. Referenced files reopen using the
saved feature and segment positions. If you reorder the source, relink and
choose again. For an older embedded GPX overlay, reimport the original file
to recover segment breaks.

Use WGS 84 degrees for route lines. GeoJSON and KML use longitude then
latitude. GPX uses named latitude and longitude attributes. Elevations are
in metres and GPX times need a UTC offset or `Z`. A file can contain up to
100,000 input points across all geometries, including GPX waypoints, and up
to 100,000 GPX track segments. Empty tracks and segments keep their numbers
and appear disabled. KML placemarks can have up to 64 attributes each.
Keep feature names and IDs within 256 UTF-8 bytes. GeoJSON also
allows up to 100,000 numeric arrays, including metadata arrays, and
1,500,000 opening braces, opening brackets, commas and colons outside
strings. An invalid line coordinate stops the file import so
that a missing leg cannot silently become a shortcut.

### Find a service gap along a route

> **Experimental.** Switch to **Experimental** mode to use this. Verify its results before acting on them.

1. Open **Analysis → Analysis Results → Route Coverage** and choose a source.

   - **Imported line** uses a GPX, GeoJSON, or KML line, including hidden
     layers. A route becomes available once RidgeCast finds two different
     positions within one segment. If you imported only one segment, the
     selector keeps the original track and segment numbers.
   - **Driving route** lets you place a start, an end, and up to 18 optional
     midpoints on the 2D map. Use **Set start**, **Set end**, or **Add
     midpoint**, then click the map. Midpoints are visited in the order you
     add them, before the destination. Get directions using one of the options
     below and preview the road path on the map. Get directions again after
     editing a point.

   To get directions offline, choose **Download road data…**, select a
   [Geofabrik region](https://download.geofabrik.de/), and click **Download and
   install**. You can also choose **Import road data…** to use an existing
   OpenStreetMap .osm.pbf file. The extract limit is 512 MiB, and large
   decoded extracts can also exceed the preparation limit. Choose a smaller
   region if prompted. RidgeCast keeps one prepared region in its active
   cache. Installing another replaces it after the new graph is ready.
   Downloading requests the region from Geofabrik. **Get directions** then
   calculates the road line locally and can take ten seconds or longer.
   Each point must snap to an OpenStreetMap road node within 250 m. On
   sparsely mapped roads, place points close to intersections or bends.
   Local routing uses the mapped road direction, way access and supported
   turn restrictions. Use the preview to check the planned path. The local
   graph does not include live traffic, conditional restrictions or barriers
   tagged only on individual points.

   **Use online routing** sends the selected coordinates to the
   [FOSSGIS routing service](https://routing.openstreetmap.de/about.html).
   The service logs requests and snaps points to nearby drivable roads.
   Both options use [OpenStreetMap data](https://www.openstreetmap.org/copyright).
   The planned route stays in the current session.
2. Use the coverage controls to solve two-way coverage for all enabled radios
   together at the intended receiver height. Check the minimum margin in
   Analysis Results. RidgeCast uses the displayed effective margin.
3. Click **Measure route**. Select the longest gap or any interval to zoom
   to its start. The map marks the start and outlines its supporting cell
   while the result is current and open. Outside the grid there is no
   supporting cell. The panel shows approximate distances from the start of
   travel. Hover over a row for the distance from that segment's start.
   Starts beyond the map's latitude range (about 85.05° north or south)
   retain their coordinates in both exports. Zoom and map markers are
   unavailable for those starts.
4. Use **Copy as CSV** for coordinates, distances in metres and supporting
   hex IDs. Each interval can span several rows as the route turns or
   crosses cells. The first row identifies the contributing radios.
   To keep a spreadsheet from evaluating an imported ID as a formula, CSV
   prefixes formula-like IDs with an apostrophe. To keep pasted IDs in one
   cell, CSV shows tabs and line breaks as `\t`, `\r` and `\n` and doubles
   literal backslashes. **Copy report JSON** keeps the original IDs and
   includes the study settings and coverage receipt.

Served means at least one contributing radio meets the two-way threshold
locally. The percentage uses the whole traveled route. Missing evidence
and travel outside the solved grid are unresolved. Either interrupts a
confirmed gap. For example, 2 km of failure, 1 km of missing data and 3 km
of failure give a longest confirmed gap of 3 km.

Each recorded segment starts a new interval. Stops add no distance and
retracing a path counts again. Crossing the date line keeps the same
segment. On a shared edge RidgeCast counts the distance once, using the
lowest available axial cell ID in column then row order.

Cell boundaries approximate where service changes. Check a critical stretch
at a finer radius before planning around a gap. If the route exceeds
2 million candidate cell checks or 32,768 exported pieces, choose a shorter
segment or a coarser grid. Route JSON is limited to 64 MiB.
Changing the selected route or coverage inputs
makes the old result stale. Changing layer color or visibility keeps it valid.

## Export network and coverage data

1. Calculate the links or coverage you want to publish. For coverage, follow
   [Generate and export a coverage map](generate-and-export-coverage.md#calculate-coverage).
2. Choose **File → Export → GIS Data (KML, GeoJSON, GeoTIFF)…**.
3. Select **KML (.kml)**, **KMZ (.kmz)**, **GeoJSON (.geojson)**, or
   **GeoTIFF (.tif)**. KML, KMZ, and GeoJSON include available sites, links,
   and coverage. GeoTIFF contains coverage.
4. Set **Base Filename** and choose an **Output Directory** with **Browse…**.
   For KML, KMZ, or GeoJSON, check **Include Custom Vector Reference Layers**
   if you also want to share enabled reference layers.
5. Enable **Export Selected Nodes & Links Only** when the topology export should
   be restricted to the current selection. Coverage and vector layers are not
   filtered by this option.
6. Click **Export** and wait for the background export to complete.

Select at least one format RidgeCast can write. **GeoTIFF (.tif)** requires
exportable coverage cells. If you request it alongside other formats and
coverage is unavailable, the result names the skipped GeoTIFF.

**Cancel export** stops the active GIS job. **Close** only hides the dialog;
reopen it to see the same job and its eventual result. Writers stage complete
files before publishing them. Cancellation removes staging files and preserves
previous destinations, including rollback when a multi-file publication has
already started.

Use KML/KMZ for Google Earth-style map exchange, GeoJSON for vector features and
their RF attributes, and GeoTIFF for a coverage raster. GeoTIFF exports coverage
only: `Color Categories` preserves the on-map bands and `Fade Margin (dB)`
stores retained margins. Absolute received-power export requires data that
coverage cells do not retain.
Each TIFF embeds WGS84 (EPSG:4326), north-up placement, and area-registered
pixels, following the [OGC GeoTIFF standard](https://docs.ogc.org/is/19-008r4/19-008r4.html).
It opens in its geographic position without a sidecar. RidgeCast also writes a
matching `.tfw` world file using pixel-center coordinates for older readers.
Unavailable numeric pixels carry an explicit `-9999` NoData tag; unavailable
color pixels are transparent.

See [Files and interchange formats](../reference/files-and-formats.md) for the
contents and limitations of each format.

For which geometry types are read, what is skipped, and the size limits, see
[Import formats and limits](../reference/import-formats.md#vector-overlays). For
how exports are staged and how a GeoTIFF resamples hexagonal cells, see
[GIS export staging and rollback](../reference/files-and-formats.md#gis-export-staging-and-rollback).

## Share a geojson.io link

1. Choose **File → Export → geojson.io Link…** in Basic or Advanced mode.
2. Export all non-hidden nodes, or select nodes on the map and check **Selected nodes only**.
3. **Include calculated links** adds the stored directional results whose two endpoints are included. To share coverage, calculate it for the sites you want to share, then check **Include RF coverage overview**. Every contributing site must be included in the export.
4. Click **Create link** and review the feature counts and URL size. Click **Copy geojson.io link**, then paste the URL into a browser or share it directly.

The overview merges adjacent cells with matching coverage categories into areas.
Signal strength uses discrete fade-margin bands, and the overview uses the
completed run before display smoothing. RidgeCast tries the original grid
first. If it exceeds 64 KiB, RidgeCast increases the hex radius in 25% steps,
capped at 128 times the original radius. The dialog shows the attempt and
radius. **Cancel export** stops the search. RidgeCast uses the first grid that
fits and shows its radius in the result. Small areas and gaps can disappear on
a coarser grid. Use a GeoJSON file when you need individual cells and their
fade margins.

The full URL itself contains the node names, locations, and any included link
and coverage data. Anyone with the link can open it. RidgeCast generates the
full URL locally. Share the copied URL to preserve the embedded data.

RidgeCast uses Base64 to keep the embedded map smaller and caps these URLs at
64 KiB. If the map exceeds that limit, export fewer
nodes, clear links or coverage, or use **File → Export → GIS Data…** in either
mode. Choose GeoJSON, then open the `.geojson` files in geojson.io for a larger map.

### Shorten the link with Sink

1. Ask the Sink operator for an **Application Links** create token. The operator
   creates it in **Dashboard → Settings → Application Links** and allows
   `https://geojson.io` as a destination.
2. Open **Short-link settings** in the export dialog. Enter the HTTPS server
   origin, which defaults to `https://go.ridgecast.org`, along with the create
   token. Click **Save short-link settings**. RidgeCast stores the token for
   that server in Windows Credential Manager or the Linux desktop keyring
   through `secret-tool`. Linux requires `secret-tool` and an available Secret
   Service keyring. Enter a new token here after a rotation or a server change.
   RidgeCast can use the saved token after a restart. The token field stays
   blank when you reopen the dialog. Save with the field blank to keep that
   server’s saved credential.
3. After generating the map link, click **Create short link**, then **Copy
   short link**. This sends the complete map URL to the configured server,
   where it is stored. Recipients open the short link without a create token.

If RidgeCast cannot confirm the result of a request, check the Sink dashboard
before trying again. The server may already have created the link.

#### Verify the deployed destination allowlist

With a valid `go.ridgecast.org` token saved on this computer, the operator can
run these opt-in tests from a RidgeCast source checkout under the same OS account.

```powershell
cargo test --locked --lib live_go_ridgecast_denies_ -- --ignored --test-threads=1
```

The tests send only synthetic destinations on `example.com` and `example.org`.
Each requires Sink’s `403 Destination is not allowed` response. An HTTP `201`
means the deployed allowlist accepted a probe and created an unexpected short
link. Check **Dashboard → Settings → Application Links** in that case.
