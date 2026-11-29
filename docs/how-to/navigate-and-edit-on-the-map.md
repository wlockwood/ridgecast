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
   single node) to open the Node Editor dialog.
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
profile window, displaying bare-earth DEM elevation, surface/canopy clutter,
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

Right-clicking elements in the main viewport provides targeted actions.
Choose **Open in Google Maps** to open your browser with a pin at the clicked
location. On a node, the pin uses that node's coordinates, including when
several nodes are selected.

### Empty map space
- **Start Ruler Here / Add Ruler Point Here**: Initiate or extend a multi-point
  measurement path.
- **Show Ruler Profile**: Open the 2D elevation cross-section along the ruler
  route (available when at least two ruler points exist).
- **Clear Ruler**: Remove all active ruler waypoints.
- **Add Node Here**: Create and select a new radio node at the clicked
  geographic coordinate.
- **Add Marker Here**: Place an informational visual annotation marker.
- **Copy Lat/Long**: Copy the clicked decimal degree coordinates to the clipboard.
- **Details at Point** opens a readout for the clicked location. **Location &
  terrain** lists latitude, longitude, land cover, and cached bare-earth elevation
  with its dataset name when available. In Advanced mode, **Surface & clutter**
  shows available surface estimates and their supporting data, plus the source
  of the clutter height, which estimates how high buildings or vegetation
  rise above ground. When the point falls inside a calculated map cell,
  look below the terrain data for **RF coverage**, **Transmitter Height Impact**,
  or **Packet Delivery**, depending on which result is displayed on the map.

### Node
- **Edit Node <name>** (or **Edit <N> nodes**): Open the Single Node Editor (**Site Parameters**) or Bulk Node Editor.
- **Duplicate Node**: Create a copy of the site nearby with the same settings (single node only).
- **Hide Node <name>** / **Show Node <name>** (or **Hide/Show <N> nodes**): Toggle map visibility.
- **Disable Node <name>** / **Enable Node <name>** (or **Disable/Enable <N> nodes**): Toggle participation in network calculations.
- **Show Independent Paths** (Advanced, with two nodes selected): Draw up to three node-disjoint routes between the pair.
- **Delete Node <name>** (or **Delete <N> nodes**): Remove the node(s) from the network (undoable).
- **Show Neighbors** (Advanced): Temporarily hide nodes without a viable link to this node in either direction.

### Link
- **Show Link Profile**: Open the 2D path profile dialog showing terrain
  obstructions, Fresnel zone clearance, and propagation loss breakdown.

### Site Finder candidate cell (Advanced)
- **Copy evaluated site coordinates**: Copy the exact transmitter coordinate
  evaluated during the scan.
- **Review node at evaluated origin…**: Open Site Finder to confirm candidate
  parameters and create a permanent network node.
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
  Options** to adjust opacity.
- **Drawer docking**: Use **Pin** to reserve map space or **Unpin** to float the drawer.

Switch to **Advanced** for the following layer controls:
- **Amateur licenses** and **Amateur Options**: Toggle FCC amateur station markers, callsign labels, and
  marker coloring (**License class**, **Site Finder score**, or **Link count**).
- **Vector Layers**: Import and style KML, KMZ, GeoJSON, or GPX overlays.
- Under **Terrain Options**, choose hillshading, slope visualization, and
  elevation contours (10 m, 100 m, and 500 m).
- **Land cover overlay** and **Land Cover Options**: Visualize NLCD or registered WorldCover land-cover classifications and set layer opacity and blend mode.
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
