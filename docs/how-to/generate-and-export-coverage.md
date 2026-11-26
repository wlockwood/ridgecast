# Generate and export a coverage map

Use this guide to calculate coverage for one or more sites and export the result
for use in GIS software.

Coverage asks how a configured hypothetical far-end radio - the **Test Node** - would
fare around each selected site. Set its radio and antenna parameters under
**Edit test radio** inside **Coverage** in the right-hand
settings panel before calculating. The options below use the **Advanced**
interface mode. In **Basic**, choose a preset, range, and direction. Expand
**Default test radio** or **Custom test radio** to inspect the active settings
and switch to Advanced to edit them. Use **TX** when the selected site transmits
to that radio, **RX** for the reverse direction, and **Two-way** when the test
radio and the same site must reach each other.

## Calculate coverage

In Advanced, the Coverage pane's **Propagation…**, **Frequency…**, **Clutter…**,
**Thresholds…**, **Layer appearance…**, and **Benchmark…** buttons toggle their
windows: click once to open, then again to close. A highlighted button means its
window is open. **Guide** also toggles the Coverage guide; closing it this way
leaves its saved auto-show preference unchanged.

1. Select the radio nodes to evaluate. **Ctrl+A** selects non-hidden nodes.
   Enabled, visible radio sites qualify for coverage. Changing the selection starts
   or updates the background calculation automatically.
2. In the right-hand settings panel, open **Coverage** and set
   the **Default evaluation radius around a site** for the area you need, then
   begin with **Draft**. The requested cell radius measures from the center of
   a map cell to its corner. RidgeCast may use larger cells for a large run.
3. In Advanced, open **Calculation options** and choose **Vertex Grid** for continuous output or **Radial Sweep** for a faster
   exploratory result.
4. Choose **TX** (`selected node → Test Node`) to show where the
   selected nodes can be heard, or **RX** (`Test Node → selected node`)
   to show where they can hear the configured Test Node.
5. Select at least two eligible sites to show **Multi-site coverage** in Basic
   or Advanced. Choose **Strongest signal / fade margin** (`Max Fade Margin`),
   **Best serving site** (`Best Unit`), or **Coverage redundancy** (`Redundancy`).
   With one selected network radio and no amateur-license locations, Advanced
   offers a **Unique contribution of one site** checkbox (`Unique Coverage`)
   to compare that radio with the rest of the network. RidgeCast uses
   **Strongest signal / fade margin** when the saved choice is unavailable.
6. Check **Results** for progress, completion, and data gaps. Open
   **Calculation Progress…** while the run is active for more detail. If the
   draft covers the intended area, try a finer preset or adjust sampling in
   Advanced. Smaller cells add detail, and smaller angular steps add rays
   for Radial Sweep.

**Results** names the scope of the completed calculation. In Basic, **Settings
→ Recalculate All Links & Coverage** can evaluate every eligible network radio
even if only one site is selected.
The estimate above Results and the map range rings describe the current
selection. Results also identifies a drag preview, retained map, cancellation,
terrain gaps, or a run with no cells that met the selected question's criteria.
Open **Run details** for the completed run's solver, test radio, actual grid,
and data limitations. **Coverage map key** explains the colors, range rings,
and link arrows. Reports and saved HTML use the same run details.

On a first run, RidgeCast queues missing terrain, land-cover, and enabled LiDAR
data for the full evaluation area. Overlapping sites share tile requests. Coverage
uses a cache-aware processing order: sites that reuse resident terrain or share
tiles are grouped together, even when they were selected in a different order.
Terrain and land-cover preparation advances through a limited group of sites,
refilling it as calculations finish, so distant sites do not all load their tiles
ahead of the current calculation. This reduces repeated decoding when the full
selection exceeds the cache allowance; it does not guarantee an optimal order
or make a single site's oversized footprint fit. The existing large-run warning
still applies. Sites
with ready inputs calculate while other sites' downloads continue. Open
**Calculation Progress** to see counts for those activities. **Queued** sites
are waiting for a preparation slot or a calculation worker. **Checking local
data** covers reading and validating cached inputs. **Waiting for downloads**
means the check found missing inputs. **Preparing profiles** means RidgeCast is
reading the next batch of paths, and **Calculating** means it is solving
propagation. Changing the selection or settings cancels the previous run as usual.
The window's **Preparing terrain** and **Fetching LiDAR** steps can remain active
while **Sampling terrain** or **Solving coverage** progresses for ready sites.

Purple cells marked `?` mean required terrain was unavailable. A colored cell
can still have untested paths from other radios, which count toward the terrain
gaps reported in **Results**. Offline cache misses require an online download. Online source
failures need inspection in **Downloads**, and blank/NoData pixels may require
enabling a fallback terrain dataset. See
[Missing terrain and disabled datasets](../reference/data-sources-and-caches.md#missing-terrain-and-disabled-datasets)
before repeatedly recalculating.

Use **Best Unit** before analyses that require a serving-node breakdown. In the
finished map, fade margin/SNR is in dB and larger is more modeled headroom;
**Redundancy** counts nodes that meet the configured threshold. Fine resolution
and long range increase work quickly; refine the smallest useful area.

Dragging a node calculates a preview for the visible area at up to 3,000 cells.
Eligible ITM previews can use the GPU approximation. Results gives the backend
and explains when a requested GPU preview uses the CPU. Releasing the node starts
a full CPU calculation using the selected algorithm. Clutter is included in the
preview.

The population estimate shows **Unavailable** if no usable population pixels
cover the result and **partial** when some cells have data. Population bands use
one sample per covered cell. Their free-space shares require complete population
sampling of both footprints.

## Reopen coverage in a later session

Completed coverage is cached automatically for each node. **File → Save** and
**Save As…** record the selected network nodes, Test Node, coverage direction,
algorithm, coverage mode, clutter settings, and display controls.
Reopening a saved network restores the selection and loads matching grids in
the background. RidgeCast calculates missing or outdated grids. Older files
open with no selection.

Under **Settings → Terrain & Geodata Settings** (**Geodata Disk Cache**), the **Coverage** cache category
shows disk usage and lets you change its budget or clear it. The initial budget
is 1 GiB on a new configuration. Existing cache-budget files retain their chosen
limits; an absent Coverage limit means unlimited.

The cache belongs to this installation. Copying a network file to another machine
copies its settings, and coverage is calculated there unless matching cached
grids are already present. Imported coverage images and temporary selections of
FCC records are not restored by this feature; add records as network nodes to
include them in the saved selection.

## Share an interactive coverage map

Use **File → Export → Interactive Map (HTML)…** in Basic or Advanced to make a
browser map with clickable sites and link profiles. See
[Share an interactive map](share-an-interactive-map.md) for coverage scope
and file-size options.

## Export GIS data

GIS export is available in Basic and Advanced.

1. Choose **File → Export → GIS Data (KML, GeoJSON, GeoTIFF)…**.
2. Select **KML (.kml)**, **KMZ (.kmz)**, **GeoJSON (.geojson)**, or
   **GeoTIFF (.tif)**. The formats include the available data described in
   [Export network and coverage data](import-overlays-and-export-gis.md#export-network-and-coverage-data).
3. For GeoTIFF, choose **Color Categories (Default)** or **Fade Margin (dB)**.
   **Receive Power (dBm; unavailable)** produces a raster marked NoData because
   the coverage result stores margin values.
4. Optionally check **Include Custom Vector Reference Layers** or **Export Selected Nodes & Links Only**.
5. Set **Base Filename** and **Output Directory** (click **Browse…**), then click **Export** and wait for the background export to finish.

The GeoTIFF contains its own map placement. RidgeCast also writes a matching
`.tfw` world file for older readers that need a separate placement file.
Color exports use the calculated fill colors. Solid coverage exports as opaque.

## Export a coverage image (PNG/JPEG)

The image uses the main map's basemap and visible layers. It includes the
terrain overlay, land cover, cached LiDAR, and imported vector layers visible
when the export starts. Raster overlays use the tiles already drawn on the map,
preserving their colors, opacity, blending, and contours. Wait for those layers
to finish drawing before exporting. The coverage fill uses the map's opacity,
blend mode, and accessibility patterns.

RF image export uses the current completed run. When Packet Delivery
probabilities are on the map, choose **Show RF coverage** in the export
dialog. The image will show RF coverage and the Packet Delivery results will
stay available in their workbench. Use the active Height Study impact map
to save an image of that study. Restart the export if coverage changes
while the destination picker is open.

While a coverage image is rendering, **Cancel export** stops acquisition,
rasterization, statistics, and encoding. Existing image destinations remain
intact. Closing the dialog keeps the job running; reopening shows its progress
and result. Canceled jobs do not copy a newly rendered image to the clipboard.

1. Choose **File → Export → Coverage Image…**. If Packet Delivery is showing,
   click **Show RF coverage**. If there is no completed RF result, calculate
   coverage for the intended sites, then return to the export dialog.
2. Pan and zoom the map to frame the area you want to save. **Fit to Selection
   Range** frames the current selection's evaluation ranges. **Fit to Visible
   Coverage** frames the coverage or height-study layer you are saving.
3. Select an output resolution multiplier (**1x**, **2x**, **4x**, or **8x**).
4. Optionally toggle **Show links** to draw the calculated links between sites
   over the coverage, colored the way they are on the map:
   - The link colors and the distance and minimum fade-margin filters are the
     ones set in **View → Links → Link View Settings…** (available in Advanced) for the current link
     view, together with the map's global minimum SNR. Raising a filter on the
     map therefore removes those links from the image too. See
     [Map views](../reference/map-views.md) for what each setting controls.
   - Links that touch a site you have hidden are left out. Links that touch the
     currently selected sites are drawn last, so they sit on top.
   - A link is drawn if it crosses the image, even when both of its sites are
     outside it.
   - If the map's link view is **Hidden**, **Show links** still draws links, using
     the **Fade Margin** section of Link View Settings.
   - In the **Connectivity Potential** link view, the colors come from scores
     calculated in the background (see
     [connectivity priorities](../concepts/connectivity-priorities.md)).
     **Export...** stays unavailable, with a "Waiting for connectivity
     potential" message, until they are ready. If the scores change while you
     are choosing where to save, the export does not start; wait for the scores
     and export again.
5. Optionally toggle **Include site markers** to draw site dots with owner/status colors.
6. Optionally toggle **Include site labels** to draw site name labels below each marker, matching the active name mode (**Full Names** or **Short Names** configured under **View**).
7. Optionally toggle **Include site legend** to caption sites with their
   parameters. Under **Evaluation figures**, choose evaluated footprint and
   population figures. See
   [Caption sites with a legend](#caption-sites-with-a-legend) and
   [Report evaluated footprint and population](#report-evaluated-footprint-and-population)
   below.
8. Click **Export...** to choose a destination file path (`.png` or `.jpg`), or click **Copy to Clipboard** to render and copy the image directly to the system clipboard without saving a file to disk. Saving a file does not automatically copy it to the clipboard.
9. When the render finishes, **Open image** opens the file in your default image
   viewer, **Open containing folder** shows it in your file manager, and **Copy to clipboard** copies the exported image to the system clipboard at any time.

Site labels and legend text can render newly encountered characters without
displaying those names on the map first. Character availability depends on the
application's fonts.

See [Coverage modes](../reference/coverage-modes.md) for option definitions and
[Coverage maps](../concepts/coverage.md) for how the calculation works.

### Caption sites with a legend

**Include site legend** captions each site in the image with the parameters you
pick. It is available whenever there is at least one site to describe.

Which sites are captioned:

- For RF coverage, the legend uses the radios evaluated by the exported run.
- For Height Study images, the legend uses the current selection or the visible
  sites in the viewport when the selection is empty.
- At most 24 sites are captioned. The dialog reports how many were found, so a
  larger network shows the cap before you export.

**Layout** chooses between the two shapes:

- **Single box** gathers every site into one card.
- **Callouts** give each site its own card with a line back to its marker. The
  card, text, and line keep the same pixel sizes as you increase the export
  resolution.

Callouts are preselected when more than one site is being described and a single
box when there is only one. Moving the toggle yourself fixes the choice for the
rest of the session, so changing the map selection afterwards does not undo it.

**Show under each site name** picks the facts each caption carries, grouped as
Identity, Radio, and Antenna. **All** selects the built-in fields. **None**
clears every field, and **Reset** restores the built-in defaults. The default
height field follows your distance and height units preference. The site's own
name is always the first line. With no facts selected, the name is all a caption
shows. A fact that does not apply to a site
is left out rather than printed empty - an omnidirectional antenna, for example,
has no azimuth, beamwidth, or front-to-back ratio to report. Values come from
each site's resolved profile, so system inheritance and azimuth locks are
already applied.

Select **Group membership** under **Identity** to list the names of the node
groups each site belongs to. Sites without groups omit that line.

Expand **Custom attributes** to choose individual fields from the sites being
captioned. The card shows each selected attribute's name and value for sites
that have a value. This section has no buttons of its own: the **None** and
**Reset** buttons above clear these choices (the default selects no custom
attributes), and **All** leaves them unchanged.

The single box looks for open space across the image. Callouts favor positions
beside their own sites, toward the edges of the image, and line up with nearby
cards where there is room.
Cards look for clear space away from exported links and give good coverage
extra room, even if a callout has to sit a little farther from its site. Loaded
population rasters give less populated areas a small preference. Callout leaders
curve around other cards and take short detours around site labels when possible.
If a leader crosses a label, the label is drawn on top. The export status reports
any cards it could not fit. An off-screen site is listed in the single box and
receives no callout.

### Report evaluated footprint and population

Two options under **Evaluation figures** report the footprint of the current
coverage run and the population inside it. Either or both can be on.

- **Add an evaluation stats card** adds a **Whole-run evaluation** card with
  **Evaluated footprint** and **Evaluated population** totals. It is placed
  wherever it hides the least coverage, like every other card. It claims its
  position before the site cards, so the two never overlap.
- **Add each site's winning footprint** appends the same figures to each
  captioned site, below the facts you picked. Each site gets the cells assigned
  to its recorded winning owner. Because the figures go into a site's caption,
  this one needs **Include site legend** on with at least one site to describe;
  the stats card works on its own, with the legend off or with no sites in the
  viewport.

**Detail** applies to both:

| Detail | Each figure reads |
| --- | --- |
| **Totals only** (default) | Evaluated footprint, then evaluated population. |
| **Totals with ratios** | Totals plus a percentage: whole-run cards use the free-space footprint; site captions use the network's evaluated total. See the example below. |
| **Per band** | A line for Good, Fair, Marginal, and Poor, matching the map's colors, then the totals. |

**Evaluated totals include Poor cells and hidden fills.** They sum cells with
usable terrain across the whole current coverage run, including cells outside
the exported image's viewport. These totals measure the evaluation footprint;
use the per-band figures to distinguish signal quality. For example, 10 km²
Good, 5 km² Fair, 3 km² Marginal, and 2 km² Poor produce a 20 km² evaluated
footprint, with 18 km² in the three positive coverage bands. Per-site figures
total that site's winning cells, rather than every cell the site can reach.

The larger options make taller cards, which leaves the placement search less
room to keep them off the coverage. A card that will not fit is dropped and
reported in the status line after the export.

Ratios use a different denominator depending on what is being described, and
each line names which:

- A **stats card** is reported against the **free-space footprint** - cells
  within the sites' evaluation ranges that pass the Marginal cutoff using the
  same radio budget with free-space path loss instead of terrain obstruction.
  Overlaps are counted once. The numerator also includes Poor cells, so both
  area and population ratios can exceed 100%. These ratios compare evaluated
  totals with a baseline under the chosen radio, range, and threshold
  assumptions; they do not measure usable service.
- A **site** is reported against the **network footprint** - the whole run's
  evaluated total. This is the share assigned to that site's winning cells.
  The free-space footprint is deduplicated across every site, so it cannot
  serve as a site's own free-space baseline.

For example, if the free-space footprint is 100 km² and the evaluated footprint
is 40 km², the stats card's area ratio is 40%. If one site's winning cells make
up 10 km² of those 40 km², its area share is 25%. Population shares use people
in the corresponding footprints rather than area, so they can differ from
area ratios. If the evaluated footprint is instead 120 km², its ratio to the
100 km² free-space footprint is 120%. A ratio is omitted when its denominator
is zero, independently for area and population.

Two limits are worth knowing before you rely on these figures:

- **Per-site figures need a merge mode that records who won each cell.**
  Calculate coverage with **Best Unit**, **Redundancy**, or **Unique
  Coverage**. **Max Fade Margin** keeps the strongest signal without recording
  whose it was, so per-site figures cannot be worked out and the option is
  disabled with a tooltip saying so. The stats card works in every mode.
- **Population needs a WorldPop raster to be loaded.** With none, the figures
  report land area only, and the dialog says so before you export. No
  population line is printed rather than a population of zero - over a populated
  area a confident "0" would be worse than saying nothing. See
  [Data, caches, mirrors, and working offline](../data-and-caching.md) for which
  countries download quickly.

Land area is measured from each drawn cell's own polygon, so cells at different
latitudes contribute the ground they actually cover. Cells whose terrain was
unavailable offline are left out of both figures, because nothing was computed
for that ground.

## Compare transmitter heights

1. Choose **File → Export → Analysis Results → Height Study GIF…** in either
   mode, or **Analysis → Planning → Transmitter Height Impact…** in Advanced.
   Pick an enabled, visible radio under **Transmitter**.
2. Enter **Lower height** and **Higher height** in your selected height units
   (m or ft). These heights use the transmitter's configured **Ground** or
   **Surface** reference. The study keeps its other radio settings and coverage
   range fixed. It uses TX Coverage from the chosen
   transmitter to the test radio shown in **Coverage**, regardless of the
   current map direction. In Advanced, use **Coverage → Edit test radio**
   to change that radio before running the study. The study captures that radio and **Settings → Fade
   Margin Settings → Visible Link Threshold (dB)** when it starts.
3. Choose one of two study modes:
   - **Height impact map**: choose this option and click **Calculate** to compare
     the lower and higher heights directly. Green cells gain
     coverage at the higher height and red cells lose coverage. The captured
     visible-link threshold defines what counts as covered. The result reports
     gained, lost, and net area. Clear **Show height impact on map** to return to the previous
     coverage view. **File → Export → Coverage Image…** exports the impact view as
     PNG or JPEG.
   - **Animated GIF**: choose this option, set **Height step** in your selected
     height units, and click **Calculate**
     to save an animation of coverage from the lower through the higher height. The
     higher endpoint is always included. Each frame displays its antenna height.
     Optionally include the current basemap and an SNR color legend. The basemap
     is fetched once before encoding and requires an active basemap and online
     mode.

4. Optionally check any of the following before clicking **Calculate**. All
   start unchecked.
   - **Covered population**: estimates the people in the covered cells at each
     height from loaded WorldPop 2020 rasters. If no loaded raster reaches the
     transmitter, use **Load population data** below the checkboxes; it reads the
     cached country raster or downloads it. The checkbox is available once any
     raster is loaded.
   - **Link count**: counts the other enabled, visible radios the transmitter
     links with at each height, in either direction, and how many of those links
     work both ways.
   - **Show links**: on the height impact map, draws the transmitter's links in
     place of its usual ones: green gained, red lost, white unchanged. In a GIF,
     draws them on each frame in the SNR legend's colors, without other radios'
     links. **File → Export → Coverage Image…** with **Show links** includes the
     height impact links.
   - **Covered area** (GIF only): stamps the area on each frame. The study window
     always reports it.

   **Covered population** and **Link count** also appear on a card on each GIF
   frame. Checking **Link count** or **Show links** solves links at every
   calculated height, which adds time, and the study window then reports the
   link counts.

After either study completes, the window compares the lower and higher heights
and charts covered area, plus population and links when requested, at each
calculated height. Drag the window's edges or corner to resize it; the charts
grow with it, and hovering a point shows its values. The charts and gain/loss
totals use the same cells with terrain available at every height.

The study runs in the background, leaves the network's stored antenna height
unchanged, and uses the current map viewport for GIF output. GIFs use a white
background unless **Include current basemap** is selected. They have a 4
megapixel viewport limit and a 20-frame limit. The SNR legend is omitted if
the viewport is too small, with a notice after export. Cells unavailable
offline are excluded from area totals and gain/loss comparisons. If coverage
settings change while the study runs, the study stops so its height frames
cannot use different assumptions. Use **Cancel**
to stop an in-progress study. If the required terrain exceeds the configured
cache budget, the study pauses for your decision before downloading it.

### Height study rules and limits

- **Which transmitters.** The study lists enabled, visible nodes that are not
  markers. Opening it picks the most recently selected eligible transmitter, with
  a 25 m span above its current height.
- **Height range.** The lower height must be at least 0.1 m (0.3 ft), the higher
  height at most 1,000 m (3,281 ft), and the higher must exceed the lower. A
  **Height impact map** always compares exactly those two heights.
- **GIF frames.** A GIF needs a positive step and holds at most **20** heights.
  Frames run from the lower height in steps; the higher height is always the
  final frame even if the step does not divide the span evenly (so the last
  interval can be shorter), and a range needing more than 20 heights is refused
  rather than thinned. Each frame is shown for 0.7 seconds and is labeled with
  its height.
- **GIF size.** The output is the current map viewport at one pixel per screen
  pixel and may hold at most **4,000,000 pixels** (4 megapixels); a larger
  window is refused with a message to zoom in or shrink the window. The GIF is
  written beside the chosen destination and renamed into place, so a failed or
  canceled export never damages an existing file. The SNR legend is drawn only
  when the viewport is big enough for its card, and the export reports when it
  was omitted.
- **Unavailable terrain.** A cell whose terrain was unavailable in *either*
  height is excluded from both sides of the comparison, so missing data is never
  read as gained or lost coverage. Likewise, the covered-area chart counts only
  cells with known terrain at every height, so its points are comparable. A cell
  counts as covered when its SNR reaches the captured visible-link threshold.
- **Links.** A direction counts when its modeled SNR meets the same captured
  threshold as covered cells. Links use the other radios as they were when the
  study started, and the same solver and settings as the network's own links.
  A direction the model cannot evaluate at any height is excluded at every
  height, and the window says how many were. It also says when estimates used
  missing or substitute terrain or clutter data.
- **Population.** The figure sums the covered cells, including water and land
  with no residents. It is marked **partial** when some covered cells lie outside
  every loaded raster, and **Unavailable** when all of them do.
- **GIF tracker card.** The card is omitted, with a notice after export, when the
  viewport is too small for it.
- **Isolation.** Each height runs through the normal coverage worker on its own
  channel. The node's stored height, the selection, the network's links, and the
  live coverage on the map are never changed, and changing coverage settings
  while the study runs stops it.
