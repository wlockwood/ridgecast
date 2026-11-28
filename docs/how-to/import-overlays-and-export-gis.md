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
3. Open the **Vector Layers** section of the **Layers** drawer.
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

## Export network and coverage data

1. Calculate the links or coverage you want to publish.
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
stores retained margins. `Receive Power (dBm; unavailable)` writes NoData;
absolute received powers are not retained in coverage cells.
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
