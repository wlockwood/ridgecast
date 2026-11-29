# Configure network nodes

On an [online network](share-an-online-network.md), a view link permits
inspection. With an edit link, RidgeCast saves a site after you release
it on the map, choose **Finish Edit**, or close its **Edit** window. It syncs completed edits when
connected. Look for **Unsynced changes** beside **Site Parameters** and
**Your edits uploaded** below the map. The administrator and host publisher can also
edit shared systems and groups.

Use this guide to configure radio equipment, antenna height and patterns, coverage range, network roles, and visual range circles for individual sites or across bulk selections in RidgeCast.

## Overview

Radio nodes represent repeaters or user terminals. Marker nodes annotate
locations. Set the project's shared frequency under **Settings → Network
Frequency…**. In an online network, this control requires administrator or
publisher access. Nodes inherit baseline settings from their [Radio System Profile](../reference/nodes-and-systems.md#systems).
Use site-specific overrides for equipment or coverage values that differ at
one site.

You can edit nodes in two modes:
- **Single Node Editor** (**Site Parameters**): Opens when double-clicking a node (or clicking an already-selected single node) on the map, right-clicking a node and choosing **Edit Node <name>**, or selecting a single node and choosing **Edit selected…** in the Network panel. Edits write through live to the active mesh and coalesce into a single undoable step when the window closes.
- **Bulk Node Editor**: Opens when two or more nodes are selected and you choose **Edit selected…** or pick **Edit <N> nodes** from the node context menu. Each property is gated by an **Apply** checkbox so only desired properties are changed across the selection; inherited fields (like power, gain, sensitivity, height, and range) also have an **Override** checkbox that either sets a site override or clears it back to inheriting the system/global value.

Both editor windows include an integrated **Guide** button that opens floating step-by-step help alongside the editor.

> In **Basic**, both editors offer role, node groups, system profile, **TX
> Power**, **Antenna Gain**, and **Antenna Height**. Edit a site's name and
> coordinates in **Site Parameters**. Switch to **Advanced** for receiver
> sensitivity, height reference, antenna pattern and tilt, coverage overrides,
> and range circles. In Site Parameters, Advanced also offers shortname,
> Custom Attributes, and **Risk Groups**. **Backbone Hub** is available in
> both modes so you can designate a hub before running network analysis.

In both modes, **Site Parameters** shows the inherited transmit power, antenna
gain, and height. Checking **Override** starts with the profile value. Single
site edits update the open project as you work. For a local JSON or YAML
project, use **File → Save**. For an online network, closing the editor
saves completed changes to the working file automatically.

---

## Open the Node Editor

| Method | Action | Target |
| --- | --- | --- |
| **Double-Click** | Double-click any node on the map | Opens Single Node Editor |
| **Context Menu** | Right-click a node on the map → **Edit Node <name>** (or **Edit <N> nodes**) | Opens Single Node Editor (or Bulk Editor if multiple selected) |
| **Network Panel** | Select site(s) in the left Network panel → Click **Edit selected…** | Opens Single or Bulk Node Editor |
| **Menu Bar** | Choose **Edit → Node Editor Guide** or **Help → Node Editor Guide** | Attaches help to the open editor, opens one node if no editor is open, or opens documentation if the network is empty |

---

## Single Node Editor

### 1. Identity, naming, and roles

- **Name**: The full descriptive name of the station or site (e.g., `Lookout Mountain Repeater`).
- **Shortname**: A compact abbreviation displayed on map labels and compact diagrams. Leave blank to automatically generate a shortname from the name according to project rules, or type a custom shortname. If an abbreviation exceeds the project's target length, a character count warning indicates the excess.
- **Enabled**: When checked, the node participates in RF link budget calculations, best-path analysis, and coverage overlays. Uncheck to temporarily take the station offline without removing it from the network.
- **Hidden**: Removes the node from the map and coverage. It stays in the Network list, and an enabled hidden node can still participate in analyses that include hidden sites.
- In **Advanced**, **Custom Attributes** stores named text such as **Point of contact**, **Site code**, or **Access notes**. In each row, use **×** to remove the attribute, click the pencil to rename it, or edit its value directly in the text box. Press **Enter** or leave the text box to apply an existing value. To add an attribute, choose **Add Attribute**, enter a unique name and value, then choose **Apply**. Use **Edit → Undo** or **Edit → Redo** to reverse or restore a completed change. Attributes are saved with the node in the network file, and also appear in the left **Network** panel **Details** section and in map node hover tooltips in Advanced. You can also [import attributes from a spreadsheet](../reference/controls-and-shortcuts.md#table-columns-and-custom-attributes).
- **Node Role**:
  - **Repeater**: Relay station capable of linking to other repeaters and user terminals.
  - **User**: Subscriber or client station. User nodes link only to Repeaters, never directly to other User nodes.
  - **Marker**: Non-RF map annotation. Markers do not calculate links or evaluate coverage. Choose from several visual icons including **Pin**, **Tower**, **Vehicle**, **House**, **Flag**, or **Star**.

### 2. Coordinates and clipboard exchange

- **Latitude & Longitude**: Decimal degree coordinates with interactive drag controls (0.0001° steps).
- **Copy**: Copies current coordinates formatted as `latitude, longitude` to the system clipboard.
- **Paste**: Reads coordinates from the system clipboard. Accepts decimal degrees (`45.95278, -123.93854`) or degrees-minutes-seconds (`45°57'10.00"N 123°56'18.73"W`).

### 3. System profile inheritance vs. site overrides

Nodes inherit radio parameters from their assigned **System Profile**:
- **System Profile**: Choose an existing system. In a local project or with administrator or publisher access, you can also choose a built-in profile, such as *Basic - Single-Story* or *Pocket Node*, to create an editable system. If you opened an edit invitation, assign an existing system or set site-specific overrides.
- **Transmit Power (TX Power)**: Check **Override** to set site-specific transmitter output power in dBm (0 to 50 dBm). The editor calculates and displays the equivalent wattage or milliwatts live.
- **Receiver Sensitivity (RX Sensitivity)**: Check **Override** to set minimum received power in dBm (-120 to 0 dBm) required for successful reception.
- **Antenna Gain**: Check **Override** to configure peak antenna gain in isotropic decibels (0 to 30 dBi).

### 4. Antenna height, reference datum, and tilt

- **Antenna Height**: Check **Override** to specify mast height (1 to 100 m, or feet depending on display units).
- **Measured from** in Advanced:
  - **Above ground (DEM)**: Height above bare-earth terrain.
  - **Above surface (LiDAR/clutter)**: Height above the modeled or surveyed surface, such as a rooftop.
  - The reference has its own override. Basic keeps the current inherited or overridden reference when you edit the height.
- **Antenna Tilt**: Mechanical or electrical elevation angle from -90° (downward tilt) to +90° (upward tilt), ideal for summit repeaters serving valleys.
- **Antenna Vertical Response**: Displays vertical radiation pattern curves and elevation angle attenuation.

### 5. Directional antennas and target aiming

- **Antenna Pattern**: Check **Override** to toggle between omnidirectional and directional antenna patterns:
  - **Azimuth**: Compass bearing in degrees (0–359°) indicating beam direction.
  - **Select target…**: Dropdown listing all other network nodes. Choosing a target locks the antenna azimuth (`🔒 <target>`) and continuously recomputes the great-circle bearing as either site moves; click **❌** beside the button to clear the lock and enter an azimuth manually.
  - **Front-to-Back Ratio**: Ratio in dB (0 to 40 dB) between main lobe gain and reverse radiation.

### 6. Analysis and network health

- **Backbone Hub**: Marks this station as a primary root or hub for connectivity analysis, routing trees, and reachability metrics.
- **Risk Groups**: Comma-separated list of common failure domains (e.g., `Grid-A, Mount-Hood-Tower`). Shared-risk independent-route analysis uses these labels to avoid routes with common failure domains.

### Node groups

Every node (including Radio and Marker nodes) can belong to multiple **Node Groups** simultaneously:

An edit invitation lets you assign existing groups. Creating or managing
shared groups requires administrator or publisher access.

- In either node editor, type in **Filter groups…** to find groups by name. Checked groups stay selected while hidden by the filter. Click **Clear** to remove the name filter.
- **Single Node Editor**: The **Node Groups** section starts in **Member groups** for nodes with memberships and starts collapsed for ungrouped nodes. Click the header to cycle through the views. Ungrouped nodes switch between collapsed and **All groups**. Removing the last membership in **Member groups** switches to **All groups**. In either open view, toggle a group checkbox, type a new group name and click **+ Add Group**, or click **Manage Groups…**.
- **Bulk Node Editor**: Tick **Apply** beside **Node Groups** and choose **Add to selected groups**, **Remove from selected groups**, or **Replace groups with selected**. Pick existing groups or enter semicolon-separated names for new groups when adding or replacing memberships. **Apply to <N> nodes** creates the new groups and applies the membership changes together.
- **Context Menu**: Right-click one or more nodes on the map or in the **Network** list and use the **Groups** submenu to toggle membership, choose **Remove from All Groups**, or open the manager.
- **Node Groups Manager** (**Edit → Node Groups Manager…** or **Groups…** in **Network**): Create new groups (with optional badge colors), rename or recolor existing groups, select members (**Select**, Shift adds to selection), add or remove currently selected nodes (**+ Selected** / **- Selected**), toggle RF participation (**Enable** / **Disable**) or map visibility (**Show** / **Hide**) for the whole group, filter the site list (**Filter**), or delete a group without removing its nodes.
- **Network Panel Organization**: Filter the left **Network** panel by **All Groups**, **Ungrouped**, or any group. The batch buttons apply to the filtered nodes (**Select All**, **Enable All**/**Disable All**, **Show All**/**Hide All**, **+ Selected**). Turn on **By Group** to see a collapsible section for each group. A node in multiple groups appears in each section it belongs to, with the same selection state in every row. Use **Select** in a group header to select all its members. Hold **Shift** to add those members to the current selection. Shared members count once. Hover over a node's group dots in the list to see all its group names. A colored outer ring on the map can also indicate group membership.
- **Details**: Right-click a selected node's group name to **Select Group**, **Filter to Group**, or **Remove This Node from Group**. Hold **Shift** when choosing **Select Group** to add its members to the current selection. Use **Ctrl+Z** to undo a membership removal.

### 7. Coverage limits and concentric range circles

- **Coverage Range**: Check **Override** to set a custom maximum evaluation distance (100 m to 500 km) for this node, overriding the global network setting.
- **Range Circles**: Draw concentric distance rings on the map centered on this station:
  - **Spacing**: Distance between successive concentric rings.
  - **Max Distance**: Radius of the outermost range circle.
  - **Distance Labels**: Display readouts in **Metric**, **US Customary**, **Both**, or **None** for unlabelled rings.
  - **Text Size**: Font size for viewport distance readouts.
  - **Line Weight & Outline Weight**: Pixel widths for ring strokes and contrasting outlines.
  - **Circle Color & Outline Color**: RGBA color pickers with opacity/transparency controls.

### 8. Removing a node

- Click **Remove Node** at the bottom of the editor to permanently delete the station and all attached links. This action is fully undoable with **Control+Z**.

---

## Bulk Node Editor

When multiple nodes are selected, the Bulk Node Editor lets you batch-modify parameters across every chosen station in a single operation.

1. **Selection**: Select multiple nodes by Control-clicking, dragging a lasso with Control-drag, or using **Control+A**.
2. **Apply and Override Checkboxes**: Every setting row features an **Apply** checkbox, and overridable fields also include an **Override** checkbox:
   - Only rows with **Apply checked** are written to the selected nodes.
   - Unchecking **Override** on an applied field clears the site-level override so those nodes inherit their assigned System Profile (or global Coverage Range) again.
   - Unchecked rows are left untouched on each node, preserving heterogeneous values across the network.
3. **Node Groups**: Tick **Apply** on **Node Groups** to add, remove, or replace group memberships across all selected nodes (or create new groups inline).
4. **Mixed Value Indicators**: When selected nodes have differing values for a setting, a `(mixed)` indicator appears. Checking **Apply** will overwrite all nodes with the value you select.
5. **Batch Commit**: Click **Apply to <N> nodes** at the bottom to commit all changes across all selected nodes as a single atomic undoable command (`MultipleNodesEdited`). Click **Cancel** or close the window to discard pending edits.

If a draft includes checked Advanced fields and you switch the bulk editor to
Basic, **Apply** pauses until you return to Advanced and review those fields.

## Assign groups during Bulk Add Nodes by Coordinates

In **Edit → Bulk Add Nodes by Coordinates…**, you can assign imported nodes to groups in two ways:

- **Dialog Group Picker**: Select one or more **Existing** groups and/or type new group name(s) (separated by `;` for multiple) to apply to the entire added batch.
- **`$group` Pattern Tag / Regex Group / Table Column**: Include `$group` (or `$groups`) in **Tag Pattern**, capture `(?<group>...)` in **Regex**, or map a spreadsheet **Group** column under **Table Columns** to assign per-row group names (separated by `;` for multiple groups on one row). Any group name not yet in the network is created automatically as part of the same undoable command.

---

## In-App Companion Guide

RidgeCast includes an interactive **Companion Guide** built into the Node Editor:

1. Click the **Guide** button in the header of the Single Node Editor or Bulk Node Editor.
2. The nonmodal guide window opens alongside the editor, detailing each step of the configuration process, equipment inheritance rules, and calculation impacts.
3. Check **Show guide when the node editor opens** in the guide footer to automatically display guidance whenever you open an editor window.
4. Click **Configure network nodes** at the bottom of the guide to open this comprehensive offline documentation in your system viewer.

---

## Background execution and undo safety

- **Non-blocking recalculation**: Modifying RF properties (power, frequency, antenna height, or directivity) automatically triggers background propagation and link recalculation off the UI thread without freezing map navigation.
- **Coalesced Undo**: Changes made throughout a Single Node Editor session coalesce into a single undo step when the editor closes. Press **Control+Z** to revert all edits from that session, or **Control+Y** (**Control+Shift+Z**) to redo.
