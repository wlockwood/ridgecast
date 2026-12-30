# Controls and shortcuts

## Interface mode (Basic, Advanced and Experimental)

Use the **Basic | Advanced | Experimental** toggle on the right side of the menu bar or pick
a mode in **Settings → Application Preferences**.

- **Basic** (default until changed, with a one-time notice dialog for upgrading
  users) streamlines the interface around placing and grouping sites, adding
  nodes by coordinates, measuring paths with the Multi-Point Ruler, inspecting
  Link Profiles, and running TX, RX, or two-way coverage maps with an adjustable
  cell radius. Node details and editors
  show site identity, coordinates, groups, system profile, **TX Power**,
  **Antenna Gain**, and **Antenna Height**, while LiDAR controls, test-radio
  editing, and advanced analysis menus stay hidden. **File → Export** includes
  document and map exports and shortcuts to tools that export analysis results.
- **Advanced** exposes every control and menu, including **Edit test radio**,
  the **Analysis** and **Tools** menus, Site Finder, FCC
  Amateur Licenses, vector and land-cover layers, LiDAR surface settings,
  hillshade and height references, custom attributes, directional patterns and
  tilt, range circles, propagation models, ambient noise, and Terrain & Geodata
  settings.
- **Experimental** includes everything in Advanced and adds tools whose models
  or workflows are unproven. Verify their results before acting on them.
  - [Traffic Simulation](../how-to/analyze-packet-delivery.md#traffic-simulation)
  - [Route coverage and driving routes](../how-to/import-overlays-and-export-gis.md#find-a-service-gap-along-a-route)
  - [Optimize Network Sites](../how-to/optimize-network-sites.md), [Compare builds](network-analysis.md#compare-builds)
    and Site Finder [finalist checks](../how-to/find-and-validate-a-site.md#verify-pinned-finalists)
  - [Drive Test](../how-to/compare-field-logs.md), [Field Evidence](../how-to/validate-field-observations.md)
    and [Waev Comparison](../how-to/compare-waev-observations.md)
  - Per-radio frequencies, [radios at the same site](nodes-and-systems.md#radios-at-the-same-site),
    the [Channel & Tone Planner](network-analysis.md#channel-and-tone-planning),
    [repeater records, conflicts and CHIRP export](../how-to/coordinate-repeaters.md)
    and [co-channel interference](interference-scenarios.md)
  - [Single-node failure sweep, shared dependency outages and selected-node failure](../how-to/analyze-network-resilience.md),
    and [Radio checks](radio-checks.md)
  - [Microwave weather](../how-to/evaluate-a-radio-link.md#allow-for-microwave-weather),
    [measured antenna cuts](nodes-and-systems.md#optional-vertical-response-and-measured-cuts)
    and [estimated OpenStreetMap building heights](../how-to/inspect-a-viewshed.md#try-estimated-building-heights)

  Basic and Advanced still calculate with saved frequencies, co-located radios,
  channel settings, measured antenna cuts and drive-test corrections. When a project has any of these,
  the status bar shows **Experimental settings in use**; click it to switch.
- **Custom** is available in **Application Preferences → Interface mode**.
  Open **Window and panel levels** to select **Basic**, **Advanced** or
  **Experimental** for each
  surface. Surfaces without a saved level use Basic. Your choices are restored
  when you return to Custom.

Every mode restores saved coverage settings, including test radio, direction,
algorithm, and the selected comparison. A fresh project starts with
**TX**, a waist-height test radio (3 ft / 0.9144 m), and **Vertex Grid** as the
saved algorithm. With ITM, an eligible GPU drag preview uses **Radial Sweep**.
Full calculations use the saved algorithm.

The in-app guides for **Coverage**, **Layers**, the map, and the node editors
account for the controls visible in their panels or windows. If coverage offers an additional terrain dataset, the button to enable
it and try again is available in either mode. Switch to Advanced to manage
terrain sources and restore missing-dataset prompts under **Settings → Terrain &
Geodata Settings → Terrain Data Sources**.

## Planning workspace

**Network** on the left keeps the site list above selected-site details and
directional viable links. Sort by name, good links, or terrain elevation. Advanced adds Harmonic connectivity and the area and population Site score sorts. Filter by group (**All Groups**, **Ungrouped**, or a specific group), toggle **By Group** for collapsible group sections with batch **Select**, **Enable**/**Disable**, and **Hide**/**Show** actions, or open **Groups…** (**Edit → Node Groups Manager…**). Ctrl-click to select
several sites, double-click a list row to center the map, or right-click a row
for its actions (including the **Groups** submenu). **Edit selected…** supports single-site and bulk editing.
The list and details scroll separately.

In **By Group**, each shared site appears in all its groups and counts once in
the selection. Click a group's **Select** button to select its members. Hold
**Shift** to add them to the current selection. Right-click a group name under
**Details** for group selection, filtering, and membership actions.

On a narrow window, use the **Map**, **Network**, and **Coverage** tabs to keep
the map usable. Click the map or Tab to it to focus it. Use the arrow keys to pan and
plus or minus to zoom. Enter opens actions for the center of the map.

**Coverage** on the right shows the eligible selected-site count and TX, RX,
or Two-way direction. Both modes identify the hypothetical radio used at each
cell. Advanced lets you edit it.
Expand **Edit test radio** to adjust power, sensitivity, gain, height, or system
loss. In both modes, **Multi-site coverage** appears with at least two eligible
selected sites and offers strongest fade margin, best serving site, and
redundancy. Advanced offers a **Unique contribution of one site** checkbox
when exactly one eligible network radio is selected without amateur-license
locations. The site count includes enabled, visible radios and selected
amateur-license locations.

Set **Default evaluation radius around a site**, then adjust **Hex radius**
between **Finest** and **Coarsest** and check the workload estimate. Advanced
**Calculation options** includes the algorithm, the Radial Sweep angular step, and **Reset all N range
overrides** for the entire network. The requested hex radius runs from center
to corner. A radius of 50 m gives about 87 m between adjacent centers in the
nominal projected grid. The calculation may use larger cells for large jobs.
Population and calculation results follow the inputs. Coverage scrolls
independently from Network.

Open **Layers** on the map for basemap, terrain overlay, and coverage appearance.
Basic offers **Use Patterns (Colorblind)** and **Opacity**. Advanced adds
**Blur Radius (Heatmap)**, **Min Cluster Size**, **Blend**, detailed terrain
appearance, land cover, amateur locations, vector layers, and cached LiDAR
when enabled. **Pin** reserves space beside
the map; **Unpin** floats the drawer; **Close** gives the space back. Visibility
and pinning are remembered. A pinned drawer floats temporarily on smaller
windows to preserve map space, then returns when the window is widened.
The floating drawer grows and shrinks as sections open and close. Drag its
side edges to adjust its width; scrolling begins only when its contents exceed
the available window height.

In Advanced, **Layers → Data preparation** remains available with overlays
hidden. It contains **Terrain & Geodata Settings…**, visible-area terrain/land-cover
downloads, and **Prepare Offline Area…**. Provider selection and terrain source
resolution belong in Terrain & Geodata Settings, separate from display style.
Use the map's **Fit** menu to fit nodes, evaluation range, or visible coverage;
the same commands remain in **View**.

## Floating windows

Workspace panels and substantial tools offer a **Guide** button for floating
workflow help. New tool guides are on demand, with independent saved auto-show
preferences; closing the tool also closes its guide. See
[Use the in-app guides](../how-to/use-companion-guides.md) for the full list.

In Advanced, **Settings → Performance & Calibration…** and **Tools → Benchmark this computer…**
open the [computer benchmark](../how-to/benchmark-this-computer.md). If calculations
are running, it names the blocking work and offers **Show calculation progress**
or **Show Site Finder**. Start becomes available when that work finishes.

The status bar at the bottom of the window shows **Links**, **Coverage**, and,
only while it runs in Advanced, **Ham links**. Each readout keeps a fixed width, so the others
do not shift as its text changes.

- **Links** shows a progress meter with the percentage and estimated time left
  while links calculate. Otherwise it shows **Calculated (N)**, where N is the
  number of links, or **Incomplete (N)** when a calculation was stopped or
  interrupted before every link was recomputed.
- **Coverage** shows node progress with an estimate, then **Assembling map**
  while the final map is built. Afterward it shows **Ready** when the current
  coverage is complete, or **Idle** when there is none.
- **Ham links** tracks the background analysis of links between selected
  amateur-license locations. These are not links in your network.

The document save status (for example **Saved**) appears after these readouts.
Click the bottom-right download status, which reads **Downloads: idle** when
idle, for **Downloads** and **Work offline**.

Click **Links**, **Coverage**, or **Ham links** while its progress meter is
visible to open **Calculation Progress**. The finished readouts (**Calculated**,
**Ready**, **Idle**) are not clickable. To see the window again, start a
recalculation from **Analysis → Recalculate** (Advanced) or **Settings →
Recalculate All Links & Coverage** (Basic), which opens it. **Stop Calculations** stops all
three kinds of work that are currently active. **Run in Background** closes the
window and lets the calculations continue. Use **Previous nodes** and
**Next nodes** to see other coverage work on large networks.

Floating windows grow and shrink vertically as sections open, results appear,
or controls are hidden. Drag their side edges to adjust width. Scrolling begins
when the contents exceed the available application-window height. Dialogs with
bottom action rows keep those actions visible while their bodies scroll;
exceptionally short windows allow the whole dialog to scroll so actions remain
reachable. Plots, horizontal tables, and compact dropdown menus retain their
own viewports.

## Map controls

### 3D inspection

The map toolbar and **View** menu switch between 2D and 3D in both interface
modes. Click the 3D pane or Tab to it before using its keyboard shortcuts.

| Action | Control |
| --- | --- |
| Pan | Primary-button drag or arrow keys |
| Zoom around the pointer | Scroll or pinch over the pane, or press **+** / **−** |
| Rotate | **Shift** + horizontal drag, secondary-button horizontal drag, navigator rotate buttons, or **Q** / **E** |
| Tilt | **Shift** + vertical drag, secondary-button vertical drag, navigator tilt buttons, or **W** / **S** |
| Face north | Click the compass heading in the navigator |
| Look straight down | **Look down** in the navigator |
| Reset the camera angles | **R**, **View → Reset 3D Camera**, or right-click empty map space |
| Exaggerate heights or restore true scale | **Relief** below **Tilt** in the 3D navigator |
| Show cached surface heights | **LiDAR / DSM** in the navigator |
| Color bare earth by obstruction height | **DSM tint** in the navigator |
| Place a site | Right-click measured terrain and choose **Add Node Here** |
| Measure direct distance and elevation change | Right-click measured terrain, choose **Measure in 3D from Here**, then click the second point |
| Compare a profile with a straight line | Open **Link Profile**, then select **Chord**, **RF ray**, **Ray + F1**, or **Path off** in the navigator |
| Review a download for missing elevations | **Load Terrain…** when the pane reports missing elevation data |
| Open the map context menu | Secondary click or **Enter** at the map center |
| Select a visible site | Click the site icon |
| Open the same node menu as in 2D | Right-click a site. A selected site keeps the group selected. Any other site becomes the only selection. |
| Inspect a directed result | Click a link line to open **Directed Link** |
| Evaluate a path between two radios | Right-click the transmitter and choose **Start Path Here**, then right-click the receiver and choose **Inspect Path to This Site** |
| Center the map on a profile sample | **Locate Sample in 3D** in **Link Profile** |
| Toggle a site in the selection | **Control**-click a site icon |

Use the [map navigation guide](../how-to/navigate-and-edit-on-the-map.md#inspect-the-map-in-3d)
for terrain, coverage, and 2D tool handoffs.

### 2D navigation and editing

| Action | Control |
| --- | --- |
| Pan or zoom the map | Drag empty map space; scroll to zoom toward the pointer |
| Select a node or amateur marker | Click it |
| Add an item to the selection | **Control-click** |
| Lasso-select | Hold **Control** and drag a freeform region |
| Append with the lasso | Hold **Control+Shift** and drag |
| Move a node | **Shift-drag** the node |
| Edit a node or nodes | Double-click the node or choose **Edit selected…**. See [Configure network nodes](../how-to/configure-network-nodes.md) |
| Open Node Editor Guide | **Edit → Node Editor Guide** or **Help → Node Editor Guide**. Shows help beside an open editor, opens one node if the editor is closed, or opens the documentation if the network is empty. |
| Clear the selection | Click empty map space |
| Replace selection with all non-hidden nodes, including offscreen nodes | **Control+A** |
| Replace selection with non-hidden nodes inside the map view | **Control+Shift+A** |
| Delete selected nodes | **Delete** or **Edit → Delete Selected Nodes** |
| Preview an unlinked pair | **Control-click** to select two radio nodes without an established link |
| Open a link profile | Right-click a link or provisional path → **Show Link Profile** |
| Open a context menu | Right-click the map, a node, a link, or a Site Finder result |
| Open Find | **Edit → Find…** or **Control+F** (**Command+F** on macOS) |
| Undo the last network edit | **Control+Z** |
| Redo the last undone edit | **Control+Y** or **Control+Shift+Z** |

Menu shortcuts use **Command** on macOS. Pointer gestures for selection and
lasso use the physical **Control** key. Text fields keep
Delete, Select All, Undo, and Redo for text editing while focused. Search always
opens and focuses its input, including when the Search window is already open.
The menu bar does not provide native **Alt+letter** access keys; use the listed
command shortcuts or open menus with the pointer.

Deleting multiple nodes asks for confirmation. The confirmation applies to the
nodes captured when requested, even if selection changes, and becomes invalid
when another network replaces the document. Node deletion is undoable.

## Save and recovery controls

| Action | Control |
| --- | --- |
| Create an empty network | **File → New Network**, **Control+N** |
| Open a network, replacing the current document | **File → Open Network…**, **Control+O** |
| Create an empty shared network and save its private admin file | **File → New Online Network…** |
| Open an invitation in Basic or Advanced | **File → Open Shared Network…** |
| Choose between joining, opening, or sharing a network | **File → Online Networks…** |
| Reopen the saved data for an online network | **File → Open Network…** or **File → Recent Networks**, then **Open Working File** |
| Save the current project; choose a location for an untitled document | **File → Save**, **Control+S** |
| Save to a different project file | **File → Save As…**, **Control+Shift+S** |
| Write the open online document to its working file | **File → Save Working File**, **Control+S** |
| Export a standalone project from an online network | **File → Export Local Copy…**, **Control+Shift+S** |
| Fetch changes from the host after your own edits finish syncing | **File → Refresh Shared Network** |
| Find and resolve an upload conflict | **Review Sync Conflict…** below the map |
| Preview new shared sites from a local project or table | **File → Import Sites into Shared Network…** |
| Review updates from a local project without replacing invitation links | **File → Update from Local Project…** as administrator or publisher |
| Upload a separate shared copy of a local network | **File → Publish Local Network…**, then **Open Published Copy** |
| Reopen a published network with its publisher credential | **File → Manage Published Networks…** |
| Manage invitations or remove a network from its host | **File → Manage This Network…** as administrator or publisher |
| Reopen the retained recovery-snapshot list | **File → Recover Unsaved Work…** |

The title's `*` and the persistent **Unsaved changes** status identify edits
that differ from the last saved content. The status changes to **Saving…** while
a save runs, **Saved** after the current content is saved, or **Save failed**
when it fails. A new empty document shows **Untitled**. **Recovery saved** and
**Recovery failed** report the independent recovery snapshot; recovery does not
make the project file current. Hover the status for the destination or error.

Before replacing or closing an unsaved local project, **Save** writes it and
continues only after success, **Discard Changes** continues without saving it,
and **Cancel** keeps it open. A canceled save-file chooser keeps the document
open. When you close or switch from an online network, RidgeCast saves its
working file. Completed edits sync separately. See [sync status and recovery](../how-to/share-an-online-network.md#edit-save-and-sync).
**Closing RidgeCast…** appears during shutdown cleanup.
See [saving and recovery](../how-to/create-and-configure-a-network.md#save-and-recover-your-work).

Selecting two nodes that do not have a calculated network link draws a dashed,
terrain-aware provisional preview. It is visual guidance, not a persisted link
result.

## Selection behavior

- **Edit → Select All Non-Hidden Nodes** and **Select Non-Hidden Nodes in Map View**
  replace the selection and exclude hidden nodes. Visible disabled nodes remain
  selectable for editing; solvers ignore them.
- Coverage uses selected enabled, visible radio nodes. An empty selection clears
  coverage; use **Control+A** to evaluate all eligible nodes.
- Route and throughput analyses require exactly two selected nodes.
- **Simulate Selected Node Failure** (Experimental mode) requires one selected node.
- **Export Selected Nodes & Links Only** retains a link only when both endpoints
  are selected. It does not filter coverage or vector layers.

## Map tools

| Tool | Location | Purpose |
| --- | --- | --- |
| Add Node at Coordinates | **Edit → Add Node at Coordinates…** | Create a single node at specific latitude and longitude coordinates in decimal degrees or degrees-minutes-seconds (DMS) markup (e.g. `45°57'10.00"N 123°56'18.73"W`), with or without hemisphere indicators. |
| Bulk Add Nodes | **Edit → Bulk Add Nodes by Coordinates…** | Import spreadsheet rows with [Table Columns](#table-columns-and-custom-attributes), or extract nodes from text and logs using [Tag Pattern](#bulk-add-tags) or [Regex](#regex-mode), and assign target group(s). |
| Node Groups Manager | **Edit → Node Groups Manager…** or **Groups…** in **Network** | Create, rename, recolor, select, batch-toggle enable/visibility, filter, or delete user node groups. |
| Multi-Point Ruler | Empty map right-click context menu | **Start Ruler Here**, **Add Ruler Point Here**, **Show Ruler Profile**, and **Clear Ruler**. Click empty map space to extend the ruler, click a section to insert a point, or click an anchor to delete it. Drag anchors to move them. Each section shows its own distance. The second point opens the terrain profile. |
| Independent Paths (Advanced) | **View → Independent Paths for Two Selected Nodes**, or right-click two selected nodes → **Show Independent Paths** | Draw up to three routes between two nodes that share no intermediate node. See [Independent paths](map-views.md#independent-paths). Clear a pinned pair from the map's right-click menu. |
| Main Viewport Guide | Map header **Guide** button, **Help → Main Viewport Guide**, or **View → Main Viewport Guide** | Open a floating help window explaining map navigation, multi-selection, Shift-dragging, lasso, and shortcuts. See [Navigate and edit on the map](../how-to/navigate-and-edit-on-the-map.md). |
| Tile Manager Mode (Advanced) | **Tools → Tile Manager Mode** | Inspect, select, and remove cached terrain, land-cover, and surface tiles on the map. |
| Packet Delivery | **File → Export → Analysis Results → Packet Delivery Results…**. Advanced also offers **Analysis → Packet Delivery…** and shortcuts in the map's right-click menu. | Estimate the probability that a packet from an origin reaches a target point, a drawn target circle, or the whole network. See [Analyze packet delivery](../how-to/analyze-packet-delivery.md). |
| Reports | **File → Export → Analysis Results → Coverage Reports…** | Rank radios by modeled area or estimated population covered and save a standalone HTML report. See [Create coverage reports](../how-to/create-coverage-reports.md). |
| Waev Comparison (experimental) | In Experimental mode, **Analysis → Waev Comparison (experimental)…** | Compare observed directional signal and receiver noise with the current link calculation. See [Compare Waev observations](../how-to/compare-waev-observations.md). |
| Find Best 5 Routes (Advanced) | Select exactly two nodes, then right-click the map → **Find Best 5 Routes** | Compare routes by **Fewer links** or **Most reliable**. Both sites must qualify and links must be calculated. |
| Site Finder | **File → Export → Analysis Results → Site Finder Results…**. Advanced also offers **Analysis → Planning → Site Finder**. | Rank candidate radio locations in the visible area. |
| Find (both modes) | **Edit → Find…** or **Control+F** (**Command+F** on macOS) | Omni-search dialog with **Auto** detection for coordinates, callsigns, mountain peaks, counties (with map outline), network nodes, and single-line addresses. Press the shortcut again to select the current search text; press **Escape** to close. |
| Find Mountain Peaks (both modes) | **Edit → Find Mountain Peaks…** or the **Peaks** scope in Find | Search U.S. summit names offline, nearest to your network nodes first. See [Find a mountain peak](../how-to/navigate-and-edit-on-the-map.md#find-a-mountain-peak). |

Find shares one primary search bar across **Auto**, **Nodes**, **Peaks**,
**FCC**, **Counties**, and **Address**, keeping your input when you switch
scopes. Use **Clear** to empty the text, filter, and results. **Auto** uses
pattern matching to route coordinates, variable-length amateur callsigns
(including wildcards like `K7*`, portable suffixes, and SSIDs), U.S. counties,
and mountain peaks before falling back to network nodes and single-line address
lookup. **FCC** adds one optional single-line **Location** filter for narrowing
license matches. When a search returns a single match, RidgeCast jumps to it
automatically with an entity-appropriate zoom level (and draws a county outline
for county matches). When multiple results match, those closest to your
existing network nodes appear first. Online street-address lookups query the
U.S. Census geocoder, and uncached county lookups fetch from Census TIGERweb
and cache polygons locally. Use **Previous** and **Next** to page through
results. Advanced adds FCC catalog management and the map overlay.

The checked **Tile Manager Mode** command enters or leaves that mode. The map
header also provides an exit. Selected tile details appear in pages of 25; use
**Previous** and **Next** to navigate them. Selection and inventory preparation
run in the background; deletion waits for the current selection to finish.
The map prepares visible tile rectangles in the background and displays up to
4,096 at once, with a zoom-in notice for denser views. Lasso, select-all, totals
and deletion still apply to the full eligible inventory. Inventory and download
states refresh in the background while the map remains available.
**Analysis → Recalculate** offers **All Links**,
**Coverage for All Active Radio Nodes**, and **All Links and Coverage**. These
commands ignore selection; coverage includes enabled, non-hidden radio nodes.
Running calculations disable these commands with an explanation. Basic has no
Analysis menu; use **Settings → Recalculate All Links & Coverage**, which runs
both calculations for every enabled, non-hidden radio node.

Both modes offer **Application Preferences** for display units, **Network
Frequency…**, **Fade Margin Settings**, and **Work Offline**. The **Best Unit
Threshold (dB)** in Fade Margin Settings requires Advanced. Switch to Advanced
for **Propagation** in Application Preferences, **Ambient Noise Settings**,
and **Terrain & Geodata Settings** for cache and source configuration.

**Help → User Guide**, **Getting Started**, and **Glossary** open local bundled
documentation (or checkout documentation during development) in the default
viewer. **About RidgeCast** shows version and build information. Third-party
license information is linked from the repository README.

## Terrain overlay and water

Enable **Terrain overlay** in the map settings panel to shade the loaded terrain.
Oceans and lakes show the basemap through in every terrain style, including
contours. While online, detailed regional water polygons download in the
background and persist for offline reuse. They preserve island holes; fractional
shoreline transparency smooths pixel edges without inventing source detail.
A valid regional tile containing no water keeps land visible.

At overview zooms below 6, RidgeCast uses bundled Natural Earth polygons.
Zooming beyond the regional source's published detail limit reuses its parent
tile. Missing regional data falls back to available cached land-cover classes
and the bundled mask. **Work Offline**, download pause and cancel apply to water
requests. Cached water belongs to the **Map tiles** budget and clear action.

Transparency uses water classification, not an elevation threshold: land below
sea level remains visible, and lakes above sea level are transparent. Elevations
used for links, coverage, and terrain profiles stay unchanged. Contours are off
by default; only enabled intervals are drawn. Contour lines
are drawn about 1.5 pixels wide whatever the slope, so gentle valley floors get
a thin line rather than a wide black band, and level ground has no line. When an
interval's lines would sit only a few pixels apart on steep ground, that
interval fades out; enable a wider interval (such as 100 m) to keep lines there.

The fallback uses [Natural Earth's 1:10 million polygons](https://www.naturalearthdata.com/downloads/10m-physical-vectors/).
Its generalized shorelines can omit small ponds, narrow rivers and tiny islands.
Loaded regional or land-cover data refreshes the terrain overlay automatically.
See [water sources and attribution](water-mask-provenance.md).

## Coordinate entry

**Add Node at Coordinates** accepts separate latitude and longitude values, or
a pair pasted into the Latitude field while Longitude is empty. **Paste and
Parse** reads a pair from the clipboard into the fields. **Center at
Coordinates** moves the map to the entered position without adding a node or
changing the zoom. Both actions accept decimal degrees and
degrees/minutes/seconds. Use a comma, semicolon, slash, newline, or space
between coordinates; a comma makes degrees/minutes/seconds pairs easier to read.
You can mix formats between fields and use signs or N/S and E/W directions;
if both a sign and direction are present, they must agree. A temporary hint
points to **Paste and Parse** when a coordinate pair is pasted into one field.

Before adding, the dialog warns when latitude or longitude is zero (the equator
or prime meridian), or when the location is more than 500 km (about 311 miles)
from every existing node. Check the values, then choose **Add Node Anyway** if
the location is intentional. Invalid input reports the reason and examples.

Adding a node selects it and centers the map with nearby geographic context.
The view shows roughly 5 km along its shorter edge, expanding up to about 20 km
to include the nearest enabled, visible node within 8 km. Zoom accounts for the
map's size and latitude, independently of the coverage evaluation range.
Bulk entry selects the new nodes and fits their positions with padding; even
colocated nodes retain the minimum geographic context.

| Format | Example pair |
| --- | --- |
| Decimal degrees | `45.8383, -120.333` |
| Decimal degrees with hemispheres | `45.8383S, 120.333E` |
| Degrees and decimal minutes | `45°30.5'N, 120°15.5'W` |
| Degrees, minutes, seconds | `45°30'30"N, 120°15'30"W` |
| Colon or letter units | `45:30:30, -120d15m30s` |

Without hemisphere letters, enter latitude first, then longitude. `N`/`S`
identify latitude and `E`/`W` identify longitude, so a labelled pair can be
entered in either order, even if only one coordinate is labelled. Full names
such as `south` or `west` also work, before or after the value. Southern
latitudes and western longitudes become negative. An explicit sign must agree
with the hemisphere: `-45S` is valid; `-45N` and `+45S` are errors.

Uppercase `S` always means South. A lowercase `s` after three angular components
is a seconds unit, as in `45d30m30s`; use `S` or `south` to make that coordinate
southern. Unicode degree, prime, and minus (`−`) marks are accepted. Decimal clipboard pairs
can also be quoted, wrapped in brackets, or included in prose or JSON containing
exactly two numbers.

Latitude must be between −90 and 90, and longitude between −180 and 180.
Minutes and seconds must be less than 60 and cannot be negative. Only the last
component may include a decimal fraction. Invalid numbers, conflicting
hemispheres, and malformed angular values are rejected instead of being used
to place a node at an unintended location.

## Bulk add tags

**Edit → Bulk Add Nodes by Coordinates…** organizes bulk imports into four
collapsible sections—**Input Data**, **Parsing**, **Preview**, and **Node
Groups**—and supports three parsing modes: **Table Columns**, **Tag Pattern**,
and **Regex**.

- **Large pastes**: When pasted text exceeds 16 KB, 200 lines, or 2,000
  characters on a single line, **Input Data** automatically switches to a
  bounded read-only preview of the first 20 lines so the interface stays
  responsive. The background worker still parses every line in full.
- **Tag Pattern**: Write a template using `$tag` placeholders for coordinates
  and most scalar node settings. Open the **Tag Picker** section (collapsed by
  default) to filter tags and insert one at the cursor, or click **Edit as
  Regex** to expand the current template into **Regex** mode for direct edits.

`$lat` and `$long` (or `$lon` / `$lng`) are required. Each tag may be used
**once** per pattern; `$skip` is the exception and steps over columns you do
not want. Values that a row leaves out simply keep the node default.

Pattern compilation and input text scanning occur asynchronously on a background
worker with exact revision caching. A brief "Parsing coordinates…" status is displayed
while scanning large logs or datasets, during which the Add button remains disabled until
the latest inputs have been completely parsed and validated.

After adding a batch, RidgeCast selects the new nodes and fits their positions
with geographic context. A batch containing one node centers it on the map.

| Group | Tags |
| --- | --- |
| Position | `$lat`, `$long` |
| Identity | `$name`, `$shortname`, `$group` |
| Classification | `$node_type`, `$marker_icon`, `$system`, `$enabled`, `$hidden`, `$backbone`, `$risk_group` |
| [Repeaters](../how-to/coordinate-repeaters.md#paste-a-directory) | `$output_mhz`, `$input_mhz`, `$offset_mhz`, `$ctcss`, `$dcs`, `$dmr_color`, `$p25_nac` |
| Radio | `$tx_power`, `$rx_sensitivity`, `$noise_figure`, `$noise_bandwidth`, `$noise_floor_mode`, `$equipment_id`, `$system_loss` |
| Antenna | `$antenna_gain`, `$antenna_height`, `$antenna_height_ft`, `$height_ref`, `$directional`, `$azimuth`, `$azimuth_target`, `$front_to_back`, `$tilt` |
| Coverage | `$range_km`, `$range_mi`, `$range_m`, `$resolution`, `$angular_resolution` |
| Structure | `$skip` |

Most tags accept aliases, so a pattern can be written with your own column
headings - `$latitude`, `$lng`, `$site_name`, `$power`, `$gain`, `$height_ft`,
and `$antenna_height_agl` all work. Hover any tag in the picker for its unit,
its accepted values, and its aliases.

Notes on particular tags:

- `$system` accepts a system's name or its ID. A value matching no system is
  reported after the import rather than applied.
- `$azimuth_target` names a node to keep the antenna aimed at, and resolves
  against nodes already in the network as well as other nodes in the same
  import.
- `$antenna_height_ft` and `$range_mi` convert on import. Use them *instead of*
  their metric counterparts, not alongside them.
- `$risk_group` takes several failure domains separated by semicolons.
- `$group` (or `$groups`) assigns the node to one or more node groups separated by semicolons; missing groups are created automatically.
- Yes/no tags accept `true`/`false`, `yes`/`no`, `on`/`off`, `y`/`n`, `1`/`0`.

Three node settings have no tag, because they are structured rather than a
single value: **range circles**, **measured noise floors**, and the
**azimuth lock by node ID** (use `$azimuth_target` and name the node instead).
Set those with the node editor or with **Edit N nodes** after importing.

In the tag and manual table-column pickers, **Height reference** requires
Advanced. Existing patterns containing `$height_ref` still parse in Basic.

### Regex mode

Choose **Regex** to match records with a verbatim Rust regular expression
without automatic whitespace or wildcard rewriting:

- Enter the expression directly without outer `/.../` delimiters; `^` and `$`
  match line boundaries (multiline mode is always enabled).
- Toggle **Case-insensitive (?i)** and **Dot matches newline (?s)** to match
  across multi-line objects or mixed-case labels.
- Use named capture groups `(?<lat>...)` and `(?<lon>...)` (or `(?P<lat>...)`,
  plus any optional tag name or alias such as `(?<name>...)` or
  `(?<tx_power>...)`), or omit named groups and use positional capture groups
  (group `1` = latitude, group `2` = longitude, optional group `3` = name).
  Named capture groups also accept DMS and hemisphere coordinate text.
- Open **Named Capture Groups** (collapsed by default) to insert a
  `(?<tag>...)` snippet at the cursor; a live capture summary lists the active
  bindings and flags any unrecognized named capture groups.

### Table columns and custom attributes

Paste a spreadsheet or delimited text and choose **Table Columns** (or click
**Switch to Table Columns** when RidgeCast detects a delimited table with
latitude and longitude headers). For example, paste this CSV to add two sites
with contacts and site codes.

```csv
Name,Latitude,Longitude,Point of contact,Site code
Capitol Peak,45.8383,-120.333,"Morgan Lee, Facilities",0012
Beacon Ridge,46.1000,-121.5000,Sam Rivera,0042
```

1. Check **Separator** and **First row contains headers**. RidgeCast suggests
   both and maps recognized headings—including common variants (`lng`,
   `site_name`, `height_agl_ft`) and parenthetical units such as `Latitude (deg)`,
   `TX Power (dBm)`, and `Antenna Height (ft)`—to node fields. For a table
   without headers, map **Latitude** and **Longitude** using the column
   dropdowns.
2. Choose **Custom attribute** for a column to keep its values as text. The
   header supplies the attribute name, which you can edit. Enter a name for
   each attribute if the table has no headers. **Keep Unmapped Headers as
   Attributes** assigns all remaining named columns at once.
3. Review the names, coordinates, captured settings, and attributes inside the
   **Preview** section, then choose **Add Nodes**. The import is one undo step.
   Find the imported values in **Custom Attributes** in each node's editor, in
   **Network → Details**, and, in Advanced, in map hover tooltips (up to four
   attributes, each shortened to 48 characters).

Attribute names must be unique within the mapping (clicking **Keep Unmapped
Headers as Attributes** automatically numbers any duplicate headings). Blank
attribute cells are omitted and codes such as `0012` are kept as text. Comma,
tab, semicolon, and pipe separators handle spaces around double-quoted cells,
escaped `""` quotes, multiline quoted cells, `\r\n`/`\n`/`\r` line endings,
literal quotes inside unquoted fields (such as `45°57'10"N`), leading UTF-8
byte-order marks (BOMs), and trailing blank cells. **Whitespace** splits on runs
of spaces or tabs while keeping double-quoted fields intact. Latitude and
longitude columns accept both decimal degrees and DMS/hemisphere coordinates.
The **Preview** section counts skipped rows with line-numbered diagnostics (such
as missing/invalid coordinates, unclosed quotes, or extra non-empty columns),
and invalid numeric values in built-in node setting columns are reported after
import rather than silently dropped. **Apply to Tag Pattern** converts a mapping
of standard node fields into an editable `$tag` template.

## Undo and redo

**Edit → Undo** (**Control+Z**) and **Edit → Redo** (**Control+Y**) step through
everything stored in the network file. The history holds the last 200 steps.

Undo covers:

- Adding, duplicating, moving, editing, and deleting nodes, including bulk adds,
  bulk edits, bulk deletes, and hide/enable changes made from a context menu.
  Adding, renaming, removing, or finishing a custom attribute value records an
  undo step while the node editor is open. Other node edits are grouped as you
  work and recorded when the editor closes.
- Nodes created from Search results and from selected FCC amateur
  licences. A whole licence selection is one step.
- Radio Systems Manager changes: adding, duplicating, deleting, and editing a system.
  One gesture is one step; the change is recorded when the pointer is released
  and no field has keyboard focus, which is also when the network is re-solved.
  Dirty status and recovery capture include live field edits before that gesture
  settles.
- Node Groups Manager and group membership edits: creating, renaming,
  recoloring, or deleting node groups (including unlinking deleted groups from
  member nodes), toggling group membership from node editors or context menus,
  and assigning groups during bulk imports or network merges.
- **Network Frequency**, **Fade Margin Settings** thresholds (including the Best Unit threshold), and **Ambient Noise Settings** (in-band traffic seeds, adjacent-band desense, and population density blending).
- Importing Radio Mobile units or networks, and the choices made in the import
  collision dialog.
- Merging another RidgeCast network file into the open one with
  **File → Import → Merge Network…**. The whole merge is one step.
- Clearing per-node coverage ranges, and shrinking coverage to fit.
- Authored coverage selections/order, algorithm, TX/RX direction, merge mode,
  Test Node profile (including its range/resolution), land cover, angular
  resolution, threshold, patterns, blur, cluster size, opacity, and blend mode.
  Pointer drags produce one history step. Display-only changes redraw retained
  coverage without recalculating RF paths. Removing a selected node restores
  its coverage selection with the node when undone.
- Importing, relinking, removing, styling, or changing storage/visibility of
  vector layers.

Undo does not cross the operations that replace the whole document, because
there is no earlier state left to return to. Each warns first, and each clears
the history:

- **File → New Network** and opening a network file.
  New, Load, Recent, Quit, native window close, and update installation share
  **Save / Discard Changes / Cancel** protection, including text still being edited.
- Accepting a downloaded node-source network with **Use Imported Network**.
  **Import (Use Cache)** / **Import (Force Fresh)** fetch first and leave the
  current document intact until acceptance; failed or empty imports retain it.
- **Compact Now** in the node ID limit warning, which renumbers every node.

Analysis output - coverage overlays, Site Finder results, routes, exports - is
not part of the network file and is not undoable. Re-run the analysis instead.

## Appendix: Why the menus are arranged this way

The menu layout applies the principle of least surprise: start with the task
you want to accomplish, then choose the command whose label describes its
effect. Familiar categories, explicit scope, and opportunities to cancel help
reduce surprises. This rationale draws on Nielsen's principles of consistency,
recognition, user control, and error prevention. See
[Nielsen's usability heuristics](https://www.nngroup.com/articles/ten-usability-heuristics/).

### Familiar categories, with a place for radio planning

RidgeCast uses the following order:

| Menu | The question it answers | Examples |
| --- | --- | --- |
| **File** | What document or external file am I working with? | New Network, Open Network…, Save, Import, Export |
| **Edit** | What network content or selection do I want to change? | Undo, Add Node at Coordinates…, Radio Systems Manager, Node Groups Manager…, Delete Selected Nodes |
| **View** | How do I want to see or frame the network? | Link coloring, node labels, Connection Weakness Overlay, Fit to Visible Coverage |
| **Analysis** (Advanced) | What calculation or planning study do I want to run? | Recalculate, Network Health, Routes, Failure & Service Impact, Packet Delivery, Reports, Planning |
| **Settings** | What assumptions, sources, or preferences should apply? | Network Frequency…, Ambient Noise Settings, Terrain & Geodata Settings, Fade Margin Settings, Application Preferences, Performance & Calibration…, Work Offline |
| **Tools** (Advanced) | What supporting data operation or working mode do I need? | Prepare Data for Offline Calculations…, FCC Amateur Licenses, Tile Manager Mode |
| **Help** | Where can I learn more or identify this installation? | User Guide, Getting Started, Glossary, About RidgeCast |

File, Edit, View, and Help provide familiar anchors; Analysis gives radio
planning its own home. Microsoft's classic menu guidance recommends standard
document menus while allowing categories based on an application's tasks.
That guide was written for Windows 7 and is historical guidance, rather than
a specification for current Windows or every platform. See
[Microsoft's menu organization guidance](https://learn.microsoft.com/en-us/windows/win32/uxguide/cmd-menus#standard-menus).

The boundaries follow the user's intent, rather than whether the implementation
does calculations:

- **View versus Analysis:** **View → Node Colors → Site Score (All Nodes)**
  colors existing sites by a score; **Analysis → Planning → Site Finder**
  searches for candidate locations. Displaying a score can require computation,
  but its purpose is to interpret the map. A planning search asks for a new study.
- **Settings versus Analysis:** **Settings → Network Frequency…** changes a
  saved network assumption; **Analysis → Recalculate → All Links** requests a
  solve. Changing an assumption can also trigger recalculation. Settings is not
  restricted to cosmetic or application-wide preferences: its **Current Network**
  group identifies network parameters separately from application preferences.
- **Settings versus File versus Tools:** register a local terrain source in
  Settings, import or export a file through File, and prepare cached requirements
  through Tools. **Prepare Data for Offline Calculations…** checks the needs of
  selected tasks; it is not a general command to download an arbitrary map area.

### Grouping keeps related choices together

New, Open, Save, and Save As are directly available in File. Format-specific
commands live in Import and Export submenus. Undo and Redo come first in Edit.
Analysis groups commands by the question being studied, such as routes or
failure impact. Separators distinguish groups without adding another menu level.
These choices apply Microsoft's recommendations to group related commands and
keep frequent commands out of unnecessary submenus. See
[Microsoft's menu guidelines](https://learn.microsoft.com/en-us/windows/win32/uxguide/cmd-menus#guidelines).

Both modes offer **File → Export → Interactive Map (HTML)…**, **Links to CSV…**,
**geojson.io Link…**, **GIS Data…**, **Project Bundle…**, and **Coverage Image…**. **Analysis
Results** under the Export menu opens the tools that produce coverage reports,
Site Finder exports, height-study GIFs, Packet Delivery results, and analysis
tables. Link Profile also has an **Export…** menu in both modes. See
[Share an interactive map](../how-to/share-an-interactive-map.md).

For example, **File → Open Network…** replaces the current document after
handling unsaved work; **File → Import → Merge Network…** adds content to it.
Their different locations and verbs distinguish two operations that both read
a RidgeCast network file. Likewise, **Legacy Site List…** imports node locations,
not a coverage result.

The menu bar exposes commands for the application as a whole. Map context menus
provide actions at the clicked node or location. This distinction follows the
modern Windows guidance that a context menu attaches secondary commands to a
particular element. See [Microsoft's menus and context menus guidance](https://learn.microsoft.com/en-us/windows/apps/develop/ui/controls/menus-and-context-menus).

### Labels explain scope and what happens next

Scope matters more than brevity when similar commands affect different nodes.
**Select All Non-Hidden Nodes** includes offscreen nodes; **Select Non-Hidden
Nodes in Map View** is restricted to the viewport. Both allow disabled nodes to
be selected for editing. **Coverage for All Active Radio Nodes** instead targets
enabled, non-hidden radio nodes regardless of selection. See
[selection behavior](#selection-behavior).

Domain terms remain available alongside explanations: **Long and Strong
(Fortuity)** describes the link-coloring idea before naming the metric, while
**Single-Node Failure Sweep (N-1)** describes the study before its shorthand.
**Connection Weakness Overlay** highlights nodes with few or weak incoming and
outgoing links. For topology bottlenecks, use **Analysis → Network Health →
Critical Nodes / Articulation Points**; for a failure scenario, use
**Analysis → Failure & Service Impact**.

An ellipsis normally signals that a command needs further choices. **Save As…**
asks for a destination; **Best 5 Routes…** opens the route-objective choices.
**Best Route** runs with the current assumptions. **About RidgeCast** needs no
ellipsis just because it opens a window, and submenu arrows already indicate
another choice. This convention comes from
[Microsoft's guidance on ellipses](https://learn.microsoft.com/en-us/windows/win32/uxguide/cmd-menus#using-ellipses).
It is a useful cue, not an absolute promise: **Save** may ask for a first filename,
and **Delete Selected Nodes** asks for confirmation when several nodes are selected.

### Stable commands and reversible actions

Commands with unmet prerequisites stay in place with an explanation on hover.
For example, route commands require exactly two selected nodes, and
**Links to CSV…** requires calculated links. Keeping unavailable commands visible preserves their location
and makes prerequisites discoverable. Independent switches, such as **Tile
Manager Mode**, use a checkmark; **Normal Network View** and **Connection
Weakness Overlay** are mutually exclusive choices. These follow
[Microsoft's guidance on menu states](https://learn.microsoft.com/en-us/windows/win32/uxguide/cmd-menus#guidelines).

Actions that could lose authored work have an escape route: document replacement
offers **Save / Discard Changes / Cancel**, multiple-node deletion offers confirmation,
and network edits can be undone. These protections apply Nielsen's user-control
and error-prevention principles; see [the usability heuristics](https://www.nngroup.com/articles/ten-usability-heuristics/),
[save and recovery](#save-and-recovery-controls), and [undo and redo](#undo-and-redo).

Keyboard shortcuts provide another route to common actions. Command replaces
Ctrl on macOS, and editing keys belong to a focused text field while typing.
RidgeCast uses a shared in-window menu bar: those shortcut substitutions do not
make it a native macOS menu layout. Native **Alt+letter** menu access keys are
also unavailable. The layout therefore adopts desktop conventions selectively;
the controls documented above describe the behavior you can rely on.

## Link Profile workbench

Open **Show Link Profile** from a link's context menu. A remains left and B remains right when selecting either direction's budget. The persistent legend toggles drawing layers. **View…** changes Earth projection and equal scale, and **Fit path** resets pan/zoom. **Inspector** exposes **Path** and **Heights**, with scrolling below the plot on narrow windows. Both modes label each configured height as **above ground** or **above surface** and show ground and antenna elevations on endpoint hover. Advanced adds **Inputs**, detailed data-source information, surface elevation on hover, and the **Details** shortcut.

Click the plot or edit **Sample** to inspect physical elevations and clearance. **Go to limiting obstruction** selects the smallest signed gap below the 60% boundary. **Heights** searches the retained path in finite steps, previews a proposal, and applies the request-owned nodes only. **Control+Z** undoes application. Missing noise leaves margin Unknown and clearance solving available. **Refresh profile** creates new retained inputs. Prior results are read-only while refreshing. **Cancel preparation**, **Cancel search**, and **Close** reject their late worker results. **Export… → Copy profile CSV** preserves physical elevations and separately names the projection-dependent `drawn_ground_m`. **Guide** opens help and remembers its auto-show setting.

See [Evaluate a radio link](../how-to/evaluate-a-radio-link.md) for references, model limitations, and the complete workflow.
