# Nodes and systems

Directed channel/radio labels, assumed PHY rates in bit/s and measured/assumed
delays in ms belong to the network's saved analysis inputs, independently of
the RF radio profile and calculated links. Edit them in **Analysis Results →
Assumptions → Edit directed inputs and facility inventory**. Each ordered pair
has separate overrides; recalculation preserves them. See
[Network-analysis inputs](network-analysis.md#assumptions) for units, fallback
semantics and the distinction between contention labels and RF frequency.

## Radios at the same site

> **Experimental.** Switch to **Experimental** mode to use this. Verify its results before acting on them.

In a local project, open a node and choose **Add radio here** under **Advanced
radio settings** in Experimental mode. The editor
opens a copy with its own ID. Give it a short name, select a system and set
the antenna height, pattern and pointing independently. Use the node list
to select radios whose symbols overlap. Moving any member moves the whole
site. **Detach** separates the selected radio at its current location.
Removing a radio leaves its siblings intact. Undo restores the edit.

Under **Simulation frequency**, check **Override** to set a channel center in
MHz. Clear it to follow the network carrier. Two fixed radios need a matching center for a link. In
Experimental mode, **Follow peer** models one tunable half-duplex radio serving
one fixed peer at a time. Two followers use the network carrier. Coverage
maps use each transmitter's home channel and a matching test receiver.
Target-point Site Finder evaluates the candidate template separately on
each target radio's band. **Simplex access** records a tone or code.
A directory record supplies its own access method. **Lock assignment**
keeps the planner from changing the radio.

One node record describes one transceiver. A common `radio.site` key groups
up to 64 transceivers at identical coordinates. Older projects keep their
original nodes and inherit the project frequency. Matching coordinates
alone never create a group. Each radio has independent links and packet
delivery. No over-the-air link or wired bridge is inferred between siblings.
Analysis includes the site in their shared risks. Use the
[channel planner](network-analysis.md#channel-and-tone-planning) to check
the whole network.

## Systems

A system profile stores RF parameters shared by several nodes, including
transmit power, receive characteristics, antenna gain and height,
system losses, and an equipment-configuration identifier.
Editing a system updates nodes that inherit those values.
For the controls to assign a system and set site-specific overrides, see
[Configure network nodes](../how-to/configure-network-nodes.md).

### Starter systems

A new network opens with four system profiles covering common install heights.
Parameters other than the power, gain, and height shown below start at the same
defaults, and all four are ordinary
systems you can edit, rename, duplicate, or delete.

| System | TX power | Antenna gain | Antenna height AGL |
| --- | --- | --- | --- |
| **Basic - Single-Story** | 22 dBm | 2 dBi | 6 m (20 ft) |
| **Moderate - Second Story** | 28 dBm | 5 dBi | 8 m (26 ft) |
| **Tower** | 30 dBm | 8 dBi | 33 m (108 ft) |
| **Pocket Node** | 22 dBm | 0 dBi | 1 m (3 ft) |

Nodes that have no system assigned, or whose assigned system is missing, use
the historical Basic installation defaults: 22 dBm, 2 dBi, and 6 m AGL.

New systems start with −100 dBm receive sensitivity, 62.5 kHz noise-equivalent
bandwidth, 0 dB system loss, and an omnidirectional antenna. Noise figure is
initially unset; RidgeCast derives a legacy-equivalent value from sensitivity
and bandwidth, rather than assuming a measured receiver noise figure.
Frequency belongs to the network, not the system profile: a new network starts
at 910.525 MHz, editable under **Settings → Network Frequency…**. See
[From transmit power to fade margin](../concepts/link-budget-and-noise.md)
before relying on these receive defaults.

The built-in profiles are also available in system pickers and Systems Manager
for networks saved before these profiles existed. Choosing a built-in for a
network node adds an ordinary, editable network copy when needed, as part of
the undoable edit. A custom system named **Pocket Node** remains its own profile;
RidgeCast identifies built-ins by a stable identifier, not by their display name.

Existing saved bandwidths remain unchanged. Older system files that omit
bandwidth retain their historical 125 kHz interpretation, as do nodes resolving
without an assigned or available system. The 62.5 kHz value applies to newly
created profiles, including all four starter systems.

New Site Finder settings use **Basic - Single-Story** as the transmitter and
**Pocket Node** as the reference receiver. Opening Site Finder and using those
reference radios does not add systems to the network. Saved radio settings and
scan assumptions retain their recorded values; records predating radio
snapshots retain the historical reference radios. See
[Site Finder](../concepts/site-finder.md) for the comparison baseline and saved
scan inputs.

## Nodes

A radio node stores its location, identity, system assignment, optional node-group memberships, enabled and
visibility state, and optional overrides. A marker node is an annotation and
does not participate in propagation or network analysis.

Node overrides take precedence over the assigned system. Use overrides for
site-specific values; use a system change when every inheriting node should
change.

### Node groups

A **node group** organizes nodes by region, role, ownership, or deployment phase without affecting RF propagation. A single node can belong to multiple groups at once (multi-group tag membership).

- Each group has a display name, a stable identifier stored in the network file, and an optional RGBA **badge color**. When set, the color appears as a dot beside member nodes in the **Network** site list and as an outer ring around member nodes on the map.
- Open **Edit → Node Groups Manager…** (or click **Groups…** in the left **Network** panel) to create, rename, recolor, select, enable/disable, show/hide, filter, or delete groups. Deleting a group unlinks all member nodes while keeping the nodes themselves intact.
- Group changes and membership edits are undoable with **Control+Z**.
- See [Configure network nodes](../how-to/configure-network-nodes.md#node-groups) for editing and filtering workflows.

### Node list and details

The left **Network** panel lists all nodes, including hidden and disabled nodes. Its controls let you filter by group (**All Groups**, **Ungrouped**, or a specific group), toggle **By Group** for collapsible group sections with per-group **Select**, **Enable**/**Disable**, and **Hide**/**Show** batch actions, or open **Groups…**. Its sort
drop-down offers alphabetical name, qualifying link count, cached terrain
elevation. Advanced adds **Harmonic connectivity**, **Site score (area)**,
and **Site score (population)**.

**Harmonic connectivity** lists the best-connected radios first. A radio's score
adds up one contribution from every other radio it can reach through a chain of
links, where a *hop* is one link in that chain. A radio one hop away adds 1, one
two hops away adds 1/2, one three hops away adds 1/3, and so on, so many nearby
neighbors score highest. Only two-way links count, meaning both directions meet
the global SNR threshold. Scores are computed in the background and are
recalculated, re-sorting the list, when the network or that threshold changes.
Disabled, hidden, and marker nodes sort after the scored radios. See
[Node Harmonic Connectivity](../concepts/connectivity-priorities.md#node-harmonic-connectivity)
for the full definition.

The two site-score sorts rank sites best first by their Site Finder score,
weighted by covered land area or by covered population respectively. Scores are
computed in the background the first time a score sort is chosen. Scores refresh
when a site or Site Finder setting changes, when link calculation finishes, or
when coverage is newly calculated. The list re-sorts once scoring finishes, with
unscored sites at the bottom.

Select a row to show its details; Ctrl-click extends the selection,
double-click centers the map, and right-click opens node actions, including
**Copy Lat/Long** and **Open in Google Maps** for the right-clicked node. Click the
blank space beneath the list to clear the selection. **Details** continues to
show all selected nodes (flagging any outside the active group filter) along with
their group names. In Advanced, **Details** shows **Custom Attributes** and
map hover tooltips preview up to four of them.

Node ordering and the selected nodes' viable-link rows update in the background.
While a changed network, sort, threshold, or terrain source is being prepared,
the affected list shows **Updating node list…** or **Updating viable links…**.
Rows from an older network are not shown during that update. Selections remain
intact, and you can continue editing or selecting nodes on the map. Elevation
ordering uses available cached terrain, including local files; it does not
request downloads. The viable-link sort button cycles through SNR, distance,
and peer name. Arrows distinguish incoming and outgoing directed links.

## Antennas

Use **Advanced** to inspect **Measured from** and antenna response settings.
**Above ground (DEM)** references the selected terrain elevation, which can
include trees or buildings if the source is a surface model. **Above surface
(LiDAR/clutter)** references the modeled surface. Basic keeps the saved or inherited reference
when you change a site's antenna height.

Antennas are omnidirectional by default. A system or individual node can define
a directional antenna with an azimuth (degrees true) and front-to-back ratio
(dB), and any antenna can be given a tilt in degrees - positive above the
horizon, negative below. RidgeCast derives a half-power display beam from the
stored gain, azimuth taper, front-to-back ratio, and tilt; it is a simplified
pattern, not a measured manufacturer pattern. The link-profile plot draws that
beam for both ends of a link; see
[From transmit power to fade margin](../concepts/link-budget-and-noise.md#beamwidth).
Rated gain
applies on boresight and tapers toward the configured rear response.

An azimuth can be locked to another node. RidgeCast recomputes that bearing when
either endpoint moves.

## Other node properties

### Repeater records

A [repeater record](../how-to/coordinate-repeaters.md) stores output and input
frequencies with an access method. The node record overrides the entire
system record. These values are independent of network-wide RF settings.

### Packet timing and regional advisories

Enable **LoRa packet timing** on a system to supply outgoing hop delays.
The node editor shows peak EIRP and ERP with local overrides. Choose a region
to see advisory warnings. See [Radio checks](radio-checks.md) for presets,
the network-wide report and screening limits.

### Optional vertical response and measured cuts

In node/system antenna editors, **Local vertical RF taper** enables
`−min(Amax, 12 × ((ray elevation − stored tilt)/beamwidth)²)` dB. Supply full
half-power width in (0,180] degrees and finite maximum attenuation at least
3 dB. Half a width gives −3 dB; positive ray elevation and tilt are above the
horizon. Ray elevation uses selected terrain endpoint elevations plus physical
antenna heights, including surface-reference offsets. This adds to horizontal response
once at each TX/RX. Legacy gain is unchanged when elevation options are absent.

> **Experimental.** Measured cuts approximate a 3D pattern from two separate
> cuts. Importing and browsing them requires Experimental mode. Basic and
> Advanced still calculate with an assigned pattern and let you clear it.

In Experimental mode, choose **Import measured cuts (experimental)…** in a system or node editor.
The import assigns the pattern here and adds it to **Pattern library…**.
Choose a library entry to preview it, then **Assign** to reuse it on another
system or node. **Forget** removes a library entry and leaves assignments
intact. The library keeps up to 64 recent patterns for this session. Assigned
samples travel with saved networks. Open the library in an editor with an
existing assignment to add it back. **Clear local measured cuts** on a node
restores inheritance from its system.

[Supported files](files-and-formats.md#measured-antenna-cuts) supply relative
gain. Set rated peak gain separately. Measured azimuth replaces omni or cosine
response even if **Directional antenna** is off. Enable that option to adjust
aim or lock onto a target. A measured elevation cut replaces any analytic
vertical taper. Changes invalidate affected predictions.

Select just one site on the 2D map to see its horizontal response in gold.
The outer ring is 0 dB. Each ring inward loses 10 dB, with the center at
−40 dB or below. The plot turns with the site's bearing. The library preview
always points the antenna up. The rings show gain, independent of map scale
and terrain. The vertical wedge in the link profile remains an aiming aid.

| Property | Effect |
| --- | --- |
| **Backbone Hub** | Adds the node to the hub set used by reachability and resilience analyses. |
| **Risk Groups** | Labels shared failure domains for shared-risk route analysis. |
| **Range Circles** | Draws concentric planning-distance rings around the node with configurable spacing, colors, line and outline weights, and optional distance readouts (None, Metric, US Customary, or Both) with adjustable text size. |
| **Coverage range override** | Replaces the network-wide default coverage range for that node. |
| **Noise measurement** | Supplies a compatible measured receiver noise floor under the selected noise-floor mode. |

Selecting several nodes exposes **Edit N nodes**, which applies supported shared
changes as one undoable operation.
