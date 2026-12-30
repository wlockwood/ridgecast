# Inspect a viewshed and 360° horizon

A viewshed shows where a target of a given height has a clear line to one
observer. Use it to compare locations before running a [radio link
profile](evaluate-a-radio-link.md) or a coverage calculation.

## Start from a point

1. Right-click a point on the [map](navigate-and-edit-on-the-map.md) and
   choose **Viewshed from Here…**. In 3D, right-click terrain and choose
   **Viewshed from Here in 2D…**.
2. Enter **Observer** and **Target** heights above bare ground. For a person
   looking from a tower, use the height of their eyes. For a handheld radio
   at the other end, use the height at which someone holds it.
3. Choose **Radius** (100 m to 50 km) and **Grid**. Doubling the radius
   doubles the spacing unless you increase the grid size. Larger grids
   take longer. Observers must be within 84° of the equator.
4. Leave **Earth curvature** on for a long path. Use **k** of 1 for the
   geometric horizon or about 1.333 for the usual radio approximation.
   Larger values extend the horizon. Turn curvature off for a flat comparison.
5. Select **Cached LiDAR** to include measured tree and building heights.
   **Land-cover clutter** uses the configured heights of cached land-cover
   classes where selected LiDAR and optional building estimates are absent.
   With all three off, the view uses bare terrain.
6. Choose **Calculate viewshed**. **Cancel** stops the job. The calculation
   uses local and cached data, even when downloads are enabled. If ground
   is missing, load [terrain data](../reference/data-sources-and-caches.md)
   and calculate again.

## Try estimated building heights

> **Experimental.** Estimated building heights require Experimental mode.
> Leaving that mode unloads the layer. The heights depend on how completely
> OpenStreetMap volunteers tagged each building. Verify them before acting.

In Experimental mode, expand **OpenStreetMap buildings (experimental)** to try a small urban area where LiDAR
is missing. Use a half-width from 100 to 1,000 m. The displayed square covers
up to about 4 km². Choose a center within 80° latitude and keep the whole box
on one side of the date line. The viewshed radius is independent of this box.

- **Cache only** looks up the displayed box and exact endpoint on this computer.
- **Fetch if missing** can send one request on a cache miss. **Refresh buildings**
  sends one even on a hit. Work Offline prevents both network operations.
  A valid response replaces one of 32 slots under `osm-buildings` in the active
  cache. Each slot holds up to 4 MiB plus a key and checksum. A different
  request can replace a slot. There is no automatic refresh.
- **Use estimated building heights** controls the active session layer.
  Recalculate the viewshed or refresh [Link Profile](evaluate-a-radio-link.md)
  after a change. The orange preview shows the raw footprints on the 2D map,
  including areas where a measured surface takes priority. The counts show
  how heights were obtained. **Unload buildings** removes the session layer.
  Closing the window hides the preview and retains the active layer.

**Privacy and provider choice.** The default is the public
[Overpass API](https://dev.overpass-api.de/overpass-doc/en/preface/commons.html).
A query reveals your IP address and bounding box, including the approximate
observer position, to that provider. The response cached on your computer
also contains locations. Use only a trusted HTTPS interpreter, such as your
own service, without credentials or query parameters. Redirects are disabled.
Respect the operator's usage policy. Avoid repeated public requests.
Building data © [OpenStreetMap contributors](https://www.openstreetmap.org/copyright),
available under the Open Database License. Preserve attribution when sharing
derived maps.

The raster has 512 × 512 cells. Closed building ways are filled at cell centers.
The tallest overlapping roof wins. A valid `height` in metres or decimal feet
(`ft` or an apostrophe) takes priority. Otherwise RidgeCast assumes 3 m per
positive integral `building:levels`, or 6 m without usable tags. Empty cells
provide no estimate. The request omits relation geometry, courtyards defined
by inner rings and buildings outside the query. Very small buildings can be
missed. Overpass errors, more than 10,000 ways, more than 2,048 points per way,
excessive raster work or a large response can require a smaller box.

Selected measured LiDAR takes priority, even at zero height. Estimated roofs
can replace class-based clutter or coarse estimates on remaining samples.
RidgeCast skips this estimate over GLO-30, which can already include buildings.
A profile checks the exact terminals and samples intervals along the path.
Heights affect clearance and surface-relative mounts. The selected propagation
model and land-cover settings still govern attenuation. This scenario does
not change the network link graph, route analysis, coverage or saved settings.

## Read the result

The yellow dot is the observer. Green cells have a clear line of sight,
pink cells are hidden, and gray cells lack ground data at the target or
along the line. Clear pixels are outside the selected circle. Toggle
**Show on 2D map** to see the underlying map. If coverage obscures the
colors, hide the coverage layer. Closing the window hides the grid.

The panorama charts the highest sampled obstruction angle every half degree
within the radius. North is at both ends. Positive angles are above the
observer's local horizontal. A gap means terrain was missing along that
bearing. Drag and zoom to separate labels. Double-click to reset.

- Green points are visible, enabled network radios with their own antenna
  heights. For a mount above the surface, the selected obstruction layers
  supply the height above ground.
- Orange points are visible, individually mapped FCC amateur license
  addresses already loaded in the map. RidgeCast uses **Target** height
  for these. A license address can differ from a transmitter site. Zoom
  the map in to separate clusters and calculate again.
- A nearby target can be visible below a more distant ridge. The list below
  the plot includes labels hidden by crowding. At most 2,000 visible sites
  appear, with network radios considered first.

The grid, plot, labels and exports are a snapshot. Recalculate after changing
inputs, loading data or editing the network. Moving the observer clears the
old result. This temporary study is separate from the saved network.

## Export the grid

**GeoTIFF…** writes a north-up WGS84 raster. The outer edges follow the
pixel boundaries. Longitudes continue past ±180° for a study crossing
the date line. Some GIS programs require wrapping that raster for display.

| Byte | Meaning |
| --- | --- |
| 0 | Outside radius (NoData) |
| 1 | Unknown |
| 2 | Hidden |
| 3 | Visible |

**PNG…** writes the transparent color layer without labels, basemap or
geographic tags. Both exports use the last completed grid.

## How the calculation works

The grid is square in a local east/north approximation, using the longitude
scale at the observer. Each ray visits the nearest cell once per step along
its longer grid axis. Only intervening cells contribute obstruction height.
A target is visible if its apparent angle reaches or exceeds the largest
intervening angle. For curved Earth the apparent height drops by
`d² / (2 k R)`, where `d` is horizontal distance in metres and `R` is
6,371,000 m. This follows the [effective diameter convention in GDAL's
viewshed documentation](https://gdal.org/en/stable/programs/gdal_viewshed.html).
See [model limitations](../reference/model-limitations.md) for resolution
limits and the distinction between visibility and a usable radio link.


## Compute device

With GPU compute enabled the desktop can trace the sampled terrain and
obstruction surface on a compatible adapter. Curvature and the selected
k-factor apply on both devices. Almost grazing rays are checked on the CPU
and missing data remains unknown. CPU tracing takes over if the adapter
or dispatch is unavailable. Terrain preparation still runs on CPU workers.
