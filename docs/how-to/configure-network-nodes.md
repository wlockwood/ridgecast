# Configure network nodes

On an [online network](share-an-online-network.md), a view link permits
inspection. With an edit link, RidgeCast saves a site after you release
it on the map, choose **Finish Edit**, or close its **Edit** window. It syncs completed edits when
connected. Look for **Unsynced changes** in the editor footer and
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
- **Single Node Editor** (**Site Parameters**): Opens when double-clicking a node (or clicking an already-selected single node) on the map, right-clicking a node and choosing **Edit…**, or selecting a single node and choosing **Edit selected…** in the Network panel. Edits write through live to the active mesh and coalesce into a single undoable step when the window closes.
- **Bulk Node Editor**: Opens when two or more nodes are selected and you choose **Edit selected…** or pick **Edit `<N>` Nodes…** from the node context menu. Each property is gated by an **Apply** checkbox so only desired properties are changed across the selection; inherited fields (like power, gain, sensitivity, height, and range) also have an **Override** checkbox that either sets a site override or clears it back to inheriting the system/global value.

Both editor windows include an integrated **Guide** button that opens floating step-by-step help alongside the editor.

In the single-node editor, **Basic** starts with the site's identity and the
settings for coverage and links. **Advanced** adds receiver and antenna options,
channel planning, repeater directory, shortname, custom attributes, network
analysis, and map display. Change the interface mode in **Application
Preferences**. The Bulk Node Editor uses **Apply** and **Override** checkboxes.

Single-site edits update the open project as you work. For a local JSON or YAML
project, use **File → Save**. For an online network, choose **Finish Edit** in
the footer or close the editor to save the working file and sync when connected.

---

## Open the Node Editor

| Method | Action | Target |
| --- | --- | --- |
| **Double-Click** | Double-click any node on the map | Opens Single Node Editor |
| **Context Menu** | Right-click a node on the map → **Edit…** (or **Edit `<N>` Nodes…**) | Opens Single Node Editor (or Bulk Editor if multiple selected) |
| **Network Panel** | Select site(s) in the left Network panel → Click **Edit selected…** | Opens Single or Bulk Node Editor |
| **Menu Bar** | Choose **Edit → Node Editor Guide** or **Help → Node Editor Guide** | Attaches help to the open editor, opens one node if no editor is open, or opens documentation if the network is empty |

---

## Single Node Editor

**Site Parameters** starts with the site's name, role, visibility, and
coordinates. For radios, **Radio & Antenna** shows the values currently in
use. Check **Override** to set a value for this node. Clear it to follow the
system profile or network setting. **Node Groups** follows the coverage settings.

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

To convert directly, right-click a radio and choose **Convert to Marker**, or
right-click a marker and choose **Convert to Repeater** or **Convert to User**.
This also works on a selection: only radios are changed when converting to
markers, and only markers are changed when converting to a radio role. The
site keeps its name, location, groups, visibility, enabled state, and radio
settings; radio settings are inactive while it is a marker. A disabled or
hidden marker remains disabled or hidden when converted to a radio. Undo
restores the previous roles in one step. You can also change **Node Role** in
the single or bulk editor.

### 2. Coordinates and clipboard exchange

- **Latitude & Longitude**: Decimal degree coordinates with interactive drag controls (0.0001° steps).
- **Copy**: Copies current coordinates formatted as `latitude, longitude` to the system clipboard.
- **Paste**: Reads coordinates from the system clipboard. Accepts decimal degrees (`45.95278, -123.93854`) or degrees-minutes-seconds (`45°57'10.00"N 123°56'18.73"W`).

### 3. System profile inheritance vs. site overrides

Nodes inherit radio parameters from their assigned **System Profile**.
- **System Profile**: Choose an existing system. In a local project or with administrator or publisher access, you can also choose a built-in profile, such as *Basic - Single-Story* or *Pocket Node*, to create an editable system. If you opened an edit invitation, assign an existing system or set site-specific overrides.
- **Transmit power**: Type the transmitter output in dBm (−10 to 50 dBm). The equivalent in watts or milliwatts appears beside an inherited value and on hover for a custom value.
- **Antenna gain**: Type the peak antenna gain in isotropic decibels (−10 to 30 dBi).
- **Simulation frequency**: The home frequency used for coverage and ordinary links. For a local project, check **Override** to set a custom frequency or clear it to follow the network. The online editor shows the frequency read-only. A radio set to **Follow peer** can use another frequency for a link while coverage uses its home frequency.
- **Receiver sensitivity** in **Advanced radio settings**: Enter the receiver's rated sensitivity in dBm (−150 to 0 dBm). RidgeCast also considers the radio's required decoding margin for link evaluation.
- **Repeater directory** in Experimental mode: Stores input, output, and access details for coordination and export. Change **Simulation frequency** to change the radio's home frequency for modeling.

### 4. Antenna height, reference datum, and tilt

- **Antenna height**: Set the mast height from 1 to 1,000 m. In US customary units, enter the height in feet.
- **Measured from** shows the reference in Basic and Advanced. To change it, check **Override** on this row in Advanced.
  - **Above ground (DEM)**: Height above the selected terrain elevation. Some
    sources include trees or buildings, so check the source before adding a rooftop height.
  - **Above surface (LiDAR/clutter)**: Height above the modeled or surveyed surface, such as a rooftop.
  - The reference has its own override. Basic keeps the current inherited or overridden reference when you edit the height.
- **Antenna Tilt**: Mechanical or electrical elevation angle from -90° (downward tilt) to +90° (upward tilt), ideal for summit repeaters serving valleys.
- **Antenna Vertical Response**: Displays vertical radiation pattern curves and elevation angle attenuation.

### 5. Directional antennas and target aiming

- **Antenna pattern**: Check **Override** in **Advanced radio settings** to set an omnidirectional or directional pattern. For a directional antenna, the main radio section shows the effective bearing and any target.
  - **Azimuth**: Compass bearing in degrees (0–359°) indicating beam direction.
  - **Select target…**: Dropdown listing all other network nodes. Choosing a target locks the antenna azimuth (`🔒 <target>`) and continuously recomputes the great-circle bearing as either site moves; click **❌** beside the button to clear the lock and enter an azimuth manually.
  - **Front-to-Back Ratio**: Ratio in dB (0 to 40 dB) between main lobe gain and reverse radiation.

### 6. Analysis and network health

Open **Network analysis** in Advanced for radio sites.

- **Backbone Hub**: Marks this station as a primary root or hub for connectivity analysis, routing trees, and reachability metrics.
- **Risk Groups**: Comma-separated list of common failure domains (e.g., `Grid-A, Mount-Hood-Tower`). Shared-risk independent-route analysis uses these labels to avoid routes with common failure domains.

### Node groups

Every node (including Radio and Marker nodes) can belong to multiple **Node Groups** simultaneously:

An edit invitation lets you assign existing groups. Creating or managing
shared groups requires administrator or publisher access.

- Use **Filter groups…** or **Filter member groups…** to find groups by name. Checked groups stay selected while hidden by the filter. If a member search comes up empty, click **Show all groups** to search for a group to join. Click **Clear** to remove the name filter.
- **Single Node Editor**: The three dots next to **Node Groups** show the current view. The left dot means **Collapsed**, the middle dot means **Member groups**, and the right dot means **All groups**. Click the header to cycle through the views. Grouped nodes start in **Member groups**. Ungrouped nodes start collapsed and switch between **Collapsed** and **All groups**. Removing the last membership in **Member groups** switches to **All groups**. In either open view, toggle a group checkbox, type a new group name and click **+ Add Group**, or click **Manage Groups…**.
- **Bulk Node Editor**: Tick **Apply** beside **Node Groups** and choose **Add to selected groups**, **Remove from selected groups**, or **Replace groups with selected**. Pick existing groups or enter semicolon-separated names for new groups when adding or replacing memberships. **Apply to <N> nodes** creates the new groups and applies the membership changes together.
- **Context Menu**: Right-click one or more nodes on the map or in the **Network** list and use the **Groups** submenu to toggle membership, choose **Remove from All Groups**, or open the manager.
- **Node Groups Manager** (**Edit → Node Groups Manager…** or **Groups…** in **Network**): Create new groups (with optional badge colors), rename or recolor existing groups, select members (**Select**, Shift adds to selection), add or remove currently selected nodes (**+ Selected** / **- Selected**), toggle RF participation (**Enable** / **Disable**) or map visibility (**Show** / **Hide**) for the whole group, filter the site list (**Filter**), or delete a group without removing its nodes.
- **Network Panel Organization**: Filter the left **Network** panel by **All Groups**, **Ungrouped**, or any group. The batch buttons apply to the filtered nodes (**Select All**, **Enable All**/**Disable All**, **Show All**/**Hide All**, **+ Selected**). Turn on **By Group** to see a collapsible section for each group. A node in multiple groups appears in each section it belongs to, with the same selection state in every row. Use **Select** in a group header to select all its members. Hold **Shift** to add those members to the current selection. Shared members count once. Hover over a node's group dots in the list to see all its group names. A colored outer ring on the map can also indicate group membership.
- **Details**: Right-click a selected node's group name to **Select Group**, **Filter to Group**, or **Remove This Node from Group**. Hold **Shift** when choosing **Select Group** to add its members to the current selection. Use **Ctrl+Z** to undo a membership removal.

### 7. Coverage limits and concentric range circles

- **Coverage calculation**: Under **Calculate out to**, check **Override** to set a maximum evaluation distance (100 m to 500 km). Clear it to follow the network setting.
- **Adaptive Coverage Range (experimental)**: In Experimental mode, enable this option in **Settings** to
  [expand the evaluation range automatically](generate-and-export-coverage.md#expand-the-evaluation-range-automatically)
  during a full coverage calculation.
- **Map display → Show range circles** in Advanced: Draw distance guides centered on this site. These guides only affect the map display.
  - **Spacing**: Distance between successive concentric rings.
  - **Outer radius limit** sets the maximum distance. Only complete spacing
    intervals fit. The editor shows the requested count and outermost radius.
  - **Distance Labels**: Display readouts in **Metric**, **US Customary**, **Both**, or **None** for unlabelled rings.
  - **Text Size**: Font size for viewport distance readouts.
  - **Line Weight & Outline Weight**: Pixel widths for ring strokes and contrasting outlines.
  - **Circle Color & Outline Color**: RGBA color pickers with opacity/transparency controls.

RidgeCast prepares circle geometry in the background. Rings can briefly disappear
when you move a site or change its range. The map draws up to 512 concentric
circles in network order and up to 512 selected coverage limits separately.
When one site exceeds the remaining circle budget, the map spaces the displayed
rings farther apart and keeps the outermost complete interval. Use wider spacing
or hide other sites to see all rings. These display limits do not change the
distance used in coverage calculations.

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

## Refresh a local inventory

Use this when a recurring spreadsheet can rename or move a site. Save a copy
of the original project first if you want to keep both versions.

1. In a local project, open **Edit → Bulk Add Nodes by Coordinates…** and
   choose **Table Columns**. Paste this first table.

   ```csv
   Source,Asset,Name,Latitude,Longitude,Region
   County,001,Hill,10,20,North
   County,1,East,10,21,South
   ```

2. Check **First row contains headers**. Map Source to **Inventory source**,
   Asset to **External ID**, and Region to **Custom attribute** named
   `Region`. Check the name and coordinate mappings. Keep
   Asset as text in the spreadsheet so `001` stays distinct from `1`.
3. If Hill already exists before this first import, add a **Legacy node ID**
   column to that first table and enter Hill's numeric RidgeCast node ID in
   its row. Leave other cells in that column blank. Omit this column on
   subsequent imports. Name or location alone cannot link a site.
   Choose **Review Inventory**. For a legacy site, check **Link legacy node**
   and the node number. Select both rows, apply and save the project.
4. Reopen the saved project and repeat the mapping with this second table.

   ```csv
   Source,Asset,Name,Latitude,Longitude,Region
   County,001,Summit,11,20,
   ```

5. Select the **Update** for Summit. Its RidgeCast ID and North region stay
   the same, so other antennas still point at the same node. East appears
   as **Missing** and stays in the project. **Undo** and **Redo** each
   affect the whole selection. Reviewing this second table again shows
   Summit as **Unchanged**.

Use `[clear]` to remove a name or custom attribute. Blank cells keep existing
values. For conflicts, check both files for duplicate keys and correct the
source or project before retrying. See [inventory limits and sharing](../reference/import-formats.md#inventory-refresh).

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
