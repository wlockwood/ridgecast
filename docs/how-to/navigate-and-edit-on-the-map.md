# Navigate and edit on the map

The main viewport is RidgeCast's primary interactive canvas for inspecting
terrain, arranging radio sites, analyzing microwave and VHF/UHF paths, exploring
predicted signal coverage, and taking physical measurements. Use pointer gestures
and keyboard shortcuts to navigate and edit your network efficiently.

## Quick start

1. **Pan and zoom**: Click and drag empty map space with the primary mouse button
   to pan. Roll the mouse wheel to zoom toward the pointer. At narrow window
   widths, use the **Map**, **Network**, and **Coverage** tabs.
2. **Select a node**: Click any node to select it. Click empty map space to clear
   the selection.
3. **Multi-select nodes**: Hold **Control** and click nodes to add or remove
   them from the active selection. Advanced also lets you select FCC markers
   when the overlay is visible.
4. **Lasso-select**: Hold **Control** and drag a freehand polygon across the map
   to select visible enclosed nodes and markers. Hold **Control+Shift** and drag to
   append to the existing selection.
5. **Move a node**: Hold **Shift** and drag a node to reposition it. Approximate
   coverage can update while dragging, with a CPU fallback.
   Releasing the button commits the move and requests updated links and
   selected-site coverage.
6. **Edit site settings**: Double-click a node (or click an already-selected
   single node) to open the Node Editor dialog. See [Configure network nodes](configure-network-nodes.md)
   for radio profiles and site overrides.
7. **Inspect link profiles**: Use **Control-click** to select two radio nodes;
   a provisional path appears when no established link joins them.
   Right-click any link or provisional path
   and choose **Show Link Profile** to open an interactive 2D elevation
   cross-section with Fresnel zones and clearance metrics.
8. **Measure distances**: Right-click empty map space and choose **Start Ruler
   Here** to measure multi-point routes and view elevation profiles.
9. **Companion Guide**: Click **Guide** in the map header toolbar (beside
   **Layers** and **Fit**) or choose **Help → Main Viewport Guide** for
   secondary, nonmodal assistance.

Right-click a point and choose **Viewshed from Here…** to [check line of
sight in every direction](inspect-a-viewshed.md). In 3D, **Viewshed from
Here in 2D…** takes the selected point to the flat map.

## Find locations, nodes, peaks, counties, and licenses

Press **Control+F** (**Command+F** on macOS) or choose **Edit → Find…** to open
the **Find** omni-search dialog. Type into the single search bar and press
**Enter** (or click **Search**). Press **Escape** to close the dialog.

In the default **Auto** scope, RidgeCast detects what you typed using pattern
matching and routes it to the right lookup:

- **Coordinates** (decimal degrees, degrees-decimal-minutes, or DMS with
  optional hemisphere letters) jump straight to that point on the map, zooming
  in more closely for higher-precision coordinates.
- **Amateur radio callsigns** (variable-length prefix and suffix around the
  area digit, including wildcards such as `K7*`, portable suffixes, and APRS
  SSIDs) search the local FCC ULS catalog.
- **U.S. counties** (for example `King County, WA`, `Orleans Parish, LA`, or
  `County of Clark`) fit the map to the county and draw its boundary outline.
  Use **Clear outline** inside Find or right-click empty map space and choose
  **Clear County Outline** to remove it.
- **Mountain peaks and summits** (for example `Larch Mountain`, `Mt. St. Helens`,
  or `Capitol Peak, WA`) search the bundled offline USGS GNIS summit catalog.
- **Everything else** checks matching network nodes (by name or shortname) and
  performs a single-line address, city, ZIP, or state lookup.

Use the scope pills (**Auto**, **Nodes**, **Peaks**, **FCC**, **Counties**,
**Address**) to limit searches manually. **FCC** reveals one optional
single-line location filter for narrowing license matches by street, city,
state, or ZIP.

When a search returns **one result**, RidgeCast jumps to it automatically and
chooses a zoom level matched to the entity type (closer for street addresses
and precise coordinates, wider for tall summits, ZIP centroids, and states, or
fitted bounds for counties). When there are **multiple results**, matches
closest to your existing network nodes appear first (falling back to the map
center when the network has no nodes).

**Show on map** places a dot at a point without a visible marker. It stays while
you look at the map and clears when you click, drag, scroll, or use the keyboard.
If a regular FCC marker appears for the result, it replaces the dot.

## Find a mountain peak

Press **Control+F** (**Command+F** on macOS) and choose **Peaks** — or open
**Edit → Find Mountain Peaks…** directly. You can also type a summit name such
as **Larch Mountain** straight into **Auto**. Find matches whole words in any
order, including words from USGS alternate names, and can match the start of an
unfinished name. Terms such as *Mount*, *Mountain*, and *Peak* can be swapped or
left out.

Results show the full official name, county or equivalent, state, estimated
elevation, and straight-line distance from the nearest network node (or the map
center if the network is empty). Select a peak to center and zoom on it, or
press **Enter** in the search field to jump to the nearest result as soon as it
is ready.

The bundled U.S. summit catalog works offline. Elevations come from archived
USGS estimates and terrain samples. Archived estimates may reflect older
summit coordinates. When neither source has a value, the result displays
**Elevation unavailable**.

## Inspect the map in 3D

Choose **3D** next to **Layers** or use **View → Switch to 3D Map**. The map
keeps its center and uses a regional zoom range. Drag to pan. Hold **Shift**
and drag sideways to rotate or up and down to tilt. A secondary-button drag
works too. Scroll or pinch to zoom around the pointer. The navigator on the
right has rotate and tilt buttons. Click its compass heading to face north or
choose **Look down** for an overhead view.
A secondary click opens the context menu, where **Reset 3D Camera** restores
north-up and the initial tilt at the current location.
You can pull the camera up to 720 km from the map center. When you tilt the
view, the far edge can reach 2,000 km ahead of the camera. The area you see
depends on the pane size, latitude and camera angle. Use 2D for a wider
overview or for locations beyond about 85° latitude.

- The terrain mesh uses cached bare-earth elevations. Choose a basemap in
  **Layers**, including **Satellite / Aerial**. The pane can show lower-detail
  basemap tiles while it looks for sharper tiles. When you tilt the view,
  RidgeCast smooths distant imagery to reduce shimmer while keeping RF cell
  boundaries sharp. Diagonal hatching marks areas without measured elevations.
  Only measured terrain can hide part of a link.
  Use **Load Terrain…** to check and confirm a download for the visible area.
  Pan and orbit use the existing cache.
- Open **Relief** below **Tilt** in the 3D navigator to make ridges, valleys,
  and shallow terrain changes easier to see. Choose **1.5×**, **2×**, or **3×**
  to stretch the scene vertically. The button shows the active factor, and
  **1× True scale** restores the original proportions. Terrain, surface
  heights, antennas, and path geometry stretch together. Measurements and RF
  readouts use real distances and elevations.
- Turn on **LiDAR / DSM** in the navigator to draw cached surface elevations in
  teal. Zoom in to see details such as trees and buildings. Bare-earth terrain
  fills gaps and remains the reference for camera height, clearance, and zoom.
  RF calculations use their own settings.
- Choose **DSM tint** instead to keep the ground shape and color it by
  obstruction height. Zoom in until the navigator shows the scale. Blue
  represents 0 m, green about 20 m and red 40 m or taller. The colors use
  the same cached data, priority and fixed scale as the 2D LiDAR obstruction
  layer. Areas without obstruction data stay clear. RF coverage draws on top,
  so hide coverage to see the colors clearly. Both LiDAR options work offline.
- Right-click measured ground and choose **Add Node Here** to place and
  select a new radio. The site uses the same settings as a new 2D node.
  **Undo** removes it. **Redo** puts it back. This command requires editing
  access to the network.
- For a quick measurement, right-click measured ground and choose
  **Measure in 3D from Here**. Click another measured point to finish.
  The navigator shows the bare-ground elevation at A and B, the signed
  elevation change from A to B and the direct distance through space.
  Pan or zoom between clicks. **Clear ruler** removes both points.
  Sky, missing ground and estimated ocean surfaces cannot anchor either
  tool. With **LiDAR / DSM** raised, both use the location under the
  visible surface. Use **Start Ruler in 2D** for a multi-point profile.
- Click a site to select it in **Network**. A mast and its antenna point appear
  when the needed ground and mounting heights are available. Above-surface
  mounts can be estimated from available obstruction data. A site icon remains
  available when its antenna height cannot be placed. In dense views,
  RidgeCast gives priority to sites and links in the pane and limits the
  number of names it draws. Zoom in to separate overlapping sites.
- Right-click a node for the [same menu as in 2D](#node). If the node is part
  of the selection, you can edit the selected nodes together.
- Links use the same colors, dark outlines, and midpoint direction marks as in
  2D. The 3D view smooths the edges of both the colored lines and their
  outlines. Opposite directions run side by side. Selecting a node thickens its
  links and dims the others. Short links stay visible while there's room
  between the site icons. A 3D line needs heights for both antennas. Measured
  terrain can hide a site or part of the straight line between antennas,
  including where the Earth curves above a long path. You can still inspect
  the calculated link in **Network**.
  Click a line to open **Directed Link** for that direction. The card shows
  the stored received power, margin, path loss, and receiver reference. Choose
  **Show Link Profile** to inspect clearance and antenna-height options. The
  same action is available in a link’s context menu or its directional row in
  **Network**.
- To evaluate a pair of radios directly from the map, right-click the transmitting
  site and choose **Start Path Here**. Right-click the receiving site and choose
  **Inspect Path to This Site**. You can switch between 2D and 3D while
  choosing the two sites.
- With **Link Profile** open, the cyan line marks the accepted path ray in 3D.
  Use the [path selector](evaluate-a-radio-link.md#inspect-clearance-in-3d)
  to hide it, compare a straight chord, or show the full first Fresnel zone.
  The gold diamond marks the limiting obstruction or the sample selected in the
  profile. Hover it for clearance and source details, or use **Locate Sample in
  3D** to center it. In **Heights**, turn on **Preview proposed geometry** to
  compare the proposed ray in magenta. Use **Apply** in the profile to commit a
  proposed height to the network.
- The active RF coverage colors follow the ground. The 3D view gives more
  detail to terrain tiles that take up more screen space. This changes the
  display only. The calculated cell size stays the same. Hover a visible cell to
  read the displayed run’s metric, including the serving-site count in
  **Redundancy** mode. The readout distinguishes solved margins from any
  smoothing used in the display. **Fit to Visible Coverage** includes all
  drawn cells in 3D, including poor signal and missing RF results. Zoom in to
  read individual cells in an overview.
  Coverage can show **Previous coverage** while a new
  calculation or display update is pending. The pane identifies both missing
  RF results and gaps in terrain.

If you only changed the camera angles before returning to 2D,
RidgeCast restores the original 2D extent. **Move Site in 2D** centers the site
for Shift-dragging. **Start Ruler in 2D** and, in Advanced, **Use as Packet
Target in 2D** center the clicked ground point.
Site Finder, Packet Delivery overlays, Height Impact, Tile Manager, lasso,
and map-image export use 2D. A newly opened network starts in 2D.

## Navigation and framing

| Action | Gesture or shortcut |
| --- | --- |
| Pan across the terrain | Drag empty map space with the primary (left) mouse button |
| Zoom in or out | Roll the mouse wheel over the target location |
| Pan or zoom by keyboard | Click the map or Tab to focus it. Use the arrow keys and **+** or **−**. |
| Inspect or act at the map center | Press **Enter** with the map focused to open center actions. |
| Fit all active network nodes | **Fit → Fit to Active Nodes** in the map header, or **View → Fit to Active Nodes** |
| Fit coverage evaluation range | **Fit → Fit to Evaluation Range** in the map header, or **View → Fit to Evaluation Range** |
| Fit visible coverage cells | **Fit → Fit to Visible Coverage** in the map header, or **View → Fit to Visible Coverage** |
| Center map on a site | Double-click the site's row in the **Network** list panel |

The **Fit** menu in the top-left map toolbar provides quick framing options.
Fitting active nodes includes enabled, visible nodes (falling back to
all nodes if none are active). Fitting evaluation range frames the evaluation
bounds of selected sites, or all eligible sites with no selection. Eligible
selected FCC stations can also contribute in Advanced. **Fit to Visible Coverage**
frames the active RF coverage, Packet Delivery, or Height Impact overlay.

Adding a site through **Edit → Add Node at Coordinates…** selects and centers
the new node. The zoom shows roughly 5 km along the map's shorter edge, expanding
up to about 20 km to include the nearest enabled, visible node within 8 km.
It adapts to the map size and latitude rather than the site's coverage range.
**Bulk Add Nodes by Coordinates…** selects and fits all newly added positions
with padding, retaining the same minimum context for small or colocated groups.

## Selection and multi-selection

RidgeCast supports both point-and-click selection and freeform polygonal lasso
selection.

| Action | Control |
| --- | --- |
| Select a single node or marker | Click it |
| Toggle item in/out of selection | Hold **Control** and click the node or amateur marker |
| Freeform lasso selection | Hold **Control** and drag the primary mouse button across the map |
| Append with freeform lasso | Hold **Control+Shift** and drag the primary mouse button |
| Select all non-hidden nodes | **Control+A** or **Edit → Select All Non-Hidden Nodes** |
| Select visible non-hidden nodes | **Control+Shift+A** or **Edit → Select Non-Hidden Nodes in Map View** |
| Clear selection | Click empty map space |

### Lasso selection

Lasso selection lets you quickly gather a cluster of sites without individually
clicking each one:

1. Press and hold **Control**. Pointer gestures use the physical Control key.
   Keyboard shortcuts such as Undo use **Command** on macOS.
2. Click and hold the primary mouse button on an open area of the map.
3. Drag the cursor in a freeform loop around the nodes or FCC amateur stations
   you wish to select. A semi-transparent cyan boundary visualizes the selection
   polygon as you draw.
4. Release the mouse button. Visible nodes and markers within the polygon
   replace the previous selection. The Advanced neighbor filter also limits
   which nodes can be selected from the map.
5. To **add** more nodes to an already selected set, hold **Control+Shift**
   before dragging the lasso.

## Moving and editing nodes

| Action | Control |
| --- | --- |
| Move / reposition a node | Hold **Shift** and drag the node with the primary mouse button |
| Open Node Editor dialog | Double-click the node, or click an already selected single node |
| Delete selected nodes | Press **Delete** or choose **Edit → Delete Selected Nodes** |
| Undo last node move or edit | Press **Control+Z** or choose **Edit → Undo** |
| Redo last undone edit | Press **Control+Y** or **Control+Shift+Z**, or choose **Edit → Redo** |

### Shift-dragging nodes

When you hold **Shift** and drag a node:
- Normal map panning is suspended.
- The preview uses a ready GPU when real-time GPU preview is enabled, with
  CPU fallback. **Settings → Use Real-Time GPU Drag Preview** is an Advanced
  control available with ITM. Two-way previews use the CPU. Full coverage
  calculations use the saved algorithm. With no existing coverage or pending preview,
  movement can start the first preview immediately. After that, movements
  within the most recent visible or pending grid cell reuse it. Crossing a
  cell boundary cancels the old preview and starts a new one.
- When you release the mouse button, the node is dropped at its new geographic
  coordinates. Connected links, path elevations, and coverage overlays
  recalculate automatically. In an [online network](share-an-online-network.md#edit-save-and-sync),
  RidgeCast also saves the new location to the working file and sends it to the
  host when connected.
- If the move was accidental, press **Control+Z** to immediately restore the
  node to its original position.

Deleting multiple nodes presents a confirmation prompt showing the exact count
of affected sites. Deletions are fully recorded in the undo stack.

## Link profiles and provisional paths

| Action | Control |
| --- | --- |
| Select a link | Click the link line |
| Provisional link preview | Use **Control-click** to select two radio nodes without an established link |
| Open 2D Link Profile | Right-click the link line and choose **Show Link Profile** |

Selecting two nodes that do not share an established network link renders a
dashed, terrain-aware provisional path preview between them. Right-clicking the
provisional line and selecting **Show Link Profile** opens the interactive 2D path
profile window, displaying the selected elevation profile, surface/canopy clutter,
direct line-of-sight rays, and the 1st Fresnel zone clearance ellipse across the
entire terrain profile.

## Multi-Point Ruler

The Multi-Point Ruler allows measuring complex multi-leg paths and inspecting
ground elevation along real-world traversal routes:

1. **Start measuring**: Right-click empty map space and choose **Start Ruler Here**.
2. **Add points**: Single-click empty map space to place subsequent waypoints, or
   right-click and choose **Add Ruler Point Here**. Click an existing ruler
   section to insert a waypoint on that section.
3. **Adjust waypoints**: Drag a round waypoint anchor to move it without panning
   the map. Click an anchor to delete it.
4. **Read distance**: Each section shows its distance in your configured display
   units. For routes with multiple sections, the total appears by the final waypoint.
5. **Inspect terrain profile**: The second point opens the cross-section
   automatically. Gaps indicate unavailable terrain samples. To reopen it,
   right-click empty map space and choose
   **Show Ruler Profile** with at least two points.
6. **Clear the ruler**: Right-click empty space and choose **Clear Ruler** to
   remove all points and close the ruler profile window.

## Context menus

Right-clicking elements in the main viewport provides targeted actions grouped by
the clicked object, with the target name (or selection count) at the top and
location actions at the bottom.

### Empty map space
- **Add Node Here**: Create and select a new radio node at the clicked
  geographic coordinate.
- **Add Marker Here**: Place an informational visual annotation marker.
- **Start Ruler Here / Add Ruler Point Here**: Initiate or extend a multi-point
  measurement path.
- **Show Ruler Profile**: Open the 2D elevation cross-section along the ruler
  route (available when at least two ruler points exist).
- **Clear Ruler**: Remove all active ruler waypoints.
- **Show All Nodes** / **Show Independent Paths** / **Find Best 5 Routes** /
  **Propose Repeater Chain** / **Clear Independent Paths** (Advanced): Appear
  when a neighbor filter, two-node selection, or pinned independent paths are active.
- **Packet Delivery** (Advanced): Use the clicked coordinate as the sender
  (**Set as Packet Origin**), single receiver (**Set as Target Point**), or
  target-area center (**Center Target Circle Here**).
- **Details at Point**: Open a readout for the clicked location. **Location &
  terrain** lists latitude, longitude, land cover, and cached terrain elevation
  with its dataset name when available. In Advanced mode, **Surface & clutter**
  shows available surface estimates and their supporting data, plus the source
  of the clutter height, which estimates how high buildings or vegetation
  rise above ground. When the point falls inside a calculated map cell,
  look below the terrain data for **RF coverage**, **Transmitter Height Impact**,
  or **Packet Delivery**, depending on which result is displayed on the map.
  **Troubleshoot data…** opens a [cache check for that location](work-offline-and-manage-caches.md#troubleshoot-missing-data-at-a-point)
  in **Downloads**.
- **Copy Lat/Long**: Copy the clicked decimal degree coordinates to the clipboard.
- **Open in Google Maps**: Open your browser with a pin at the clicked location.

### Node
In both 2D and 3D, right-clicking a selected node keeps the selection.
Right-clicking any other node selects it alone. The header shows the node's
name or **`<N> Nodes Selected`**.

- **Edit…** (or **Edit `<N>` Nodes…**): Open the Single Node Editor (**Site Parameters**) or Bulk Node Editor.
- **Duplicate**: Create a copy of the site nearby with the same settings (single node only).
- **Move Site in 2D** centers a single site on the flat map for Shift-dragging.
- **Start Path Here** and **Inspect Path to This Site** open a radio path
  profile, even for a pair without a calculated link. **Cancel Path Start**
  clears the transmitter.
- **Hide** / **Show** (or **Hide/Show `<N>` Nodes**): Toggle map visibility.
- **Disable** / **Enable** (or **Disable/Enable `<N>` Nodes**): Toggle participation in network calculations (radio nodes only).
- **Groups**: Toggle group memberships, clear all groups, or open the Node Groups Manager.
- **Show Neighbors** (Advanced, radio nodes): Temporarily hide nodes without a viable link to this node in either direction (or **Show All Nodes** when a neighbor filter is active).
- **Show Independent Paths** / **Find Best 5 Routes** / **Propose Repeater Chain** (Advanced, with two nodes selected): Draw node-disjoint routes, rank the top 5 routes, or propose a repeater chain between the pair. Independent paths and repeater proposals switch to 2D for their map overlays.
- **Packet Delivery** (Advanced): Open Packet Delivery using this node (for enabled radio nodes) or its coordinates as **Set as Packet Origin**, **Set as Target Point**, or **Center Target Circle Here**.
- **Details at Point** / **Copy Lat/Long** / **Open in Google Maps**: Inspect terrain/overlay details, copy coordinates, or open a pin at the node's exact coordinates (for a multi-selection, uses the right-clicked node).
- **Delete** (or **Delete `<N>` Nodes**): Remove the node(s) from the network (undoable).

### Link
The menu header names the link's endpoints (or provisional path).
- **Show Link Profile**: Open the 2D path profile dialog showing terrain
  obstructions, Fresnel zone clearance, and propagation loss breakdown, followed
  by map creation and location actions.

### Site Finder candidate cell (Advanced)
- **Review Node at Evaluated Origin…**: Open Site Finder to confirm candidate
  parameters and create a permanent network node.
- **Copy Evaluated Site Coordinates**: Copy the exact transmitter coordinate
  evaluated during the scan.
- **Subdivide and Scan**: Trigger a 7-candidate sub-hex refinement scan around the
  selected candidate cell.

## Layers and appearance

The **Layers** button in the map header toggles the Layers drawer, which controls
how geospatial data and coverage results appear:

- **Base Map**: Select **None (White)** (plain background), **Road** (OpenStreetMap),
  **Topographic** (OpenTopoMap), or **Satellite / Aerial** (Esri World Imagery).
- **Coverage appearance**: **Use Patterns (Colorblind)** and **Opacity** are
  available in Basic. Advanced adds **Blur Radius (Heatmap)**, **Min Cluster
  Size**, and **Blend**. Signal bands live in **Settings → Fade Margin Settings**.
- **Terrain overlay**: Show elevation in either mode. Expand **Terrain
  Options** to adjust opacity. Hillshading stays in mid-greys at every zoom,
  never pure black or white. Zoomed out, it is drawn from a coarse overview of
  the 10 m tiles (see [Terrain overviews](../reference/data-sources-and-caches.md#terrain-overviews)),
  so a regional view fills in quickly without holding every 10 m tile in memory.
- **Drawer docking**: Use **Pin** to reserve map space or **Unpin** to float the drawer.

Switch to **Advanced** for the following layer controls:
- **Amateur licenses** and **Amateur Options**: Toggle FCC amateur station markers, callsign labels, and
  marker coloring (**License class**, **Site Finder score**, or **Link count**).
- **Vector Layers**: Import and style KML, KMZ, GeoJSON, or GPX overlays.
- Under **Terrain Options**, choose hillshading, slope visualization, and
  elevation contours (10 m, 100 m, and 500 m).
- **Land cover overlay** and **Land Cover Options** show cached categories and adjust opacity and blend mode. If a downloaded area looks blank after reopening the app, zoom in to a town or site. Detailed map tiles can reload cached crops from disk, while a wide overview shows the crops already in memory. Right-click a location and open **Details at Point → Location & terrain** to look for a land-cover category. If the area stays blank, use **Layers → Data preparation → Download Visible Land Cover** in Advanced to check for and fetch missing files, or use [Prepare Offline Area](work-offline-and-manage-caches.md#prepare-an-area-for-offline-work) for custom bounds.
- **Cached LiDAR hillshade** and **LiDAR Hillshade Options** (when LiDAR clutter is enabled in ITM mode): Inspect cached surface relief or clutter height without triggering downloads.

## Tile Manager Mode

Switch to **Advanced**, then choose **Tools → Tile Manager Mode**. In this mode:
- Pointer interactions are redirected to managing cached terrain, land cover,
  and surface raster tiles.
- Tile selection takes over map clicks and lasso gestures. Node dragging,
  link selection, and project editing context menus are suspended.
- Click or lasso-select tiles to inspect cache size or prune cached files from
  local disk.
- Exit Tile Manager Mode via the map header banner or menu item to restore normal
  node navigation and editing.

## Companion Guide

The **Main Viewport Guide** provides secondary, nonmodal help that floats over
the workspace:

- **Opening**: Click **Guide** in the map header toolbar (next to **Layers** and
  **Fit**), or choose **Help → Main Viewport Guide** or **View → Main Viewport
  Guide**.
- **Dismissing**: Click **Close** or **Dismiss guide**, or press **Escape** while
  interacting with the guide window. The guide dismisses without interrupting
  your work on the map.
- **Auto-show preference**: Toggle **Show guide when the map opens** at the
  bottom of the guide window. When enabled, the guide opens automatically whenever
  RidgeCast launches; turning it off preserves the setting while keeping the
  **Guide** button available whenever you need a quick reminder.
