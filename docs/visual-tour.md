# A visual tour of RidgeCast

These December 4, 2026 desktop captures show a proposed mountaintop network
along the I-5 corridor from Olympia to the Columbia River Gorge. The seven sites
are Capitol Peak, Abernathy Mountain, Mount Brynion, Mount St. Helens, Davis
Peak, Livingston Mountain, and Larch Mountain in Oregon. The radio settings
and saved link values are illustrative. The captures show the workspace before
coverage is calculated.

The Road basemap uses OpenStreetMap. The terrain overlay uses U.S. Geological
Survey elevation data via Mapzen and is set to **Multiply** so the relief
shading preserves roads and labels. [OpenStreetMap credits](https://www.openstreetmap.org/copyright)
· [Terrain data credits](https://github.com/tilezen/joerd/blob/master/docs/attribution.md)

The workspace and Coverage guide show **Basic**. The other scenes show
**Advanced**. Switch modes at the top right of the menu bar.

## Network overview

The map shows named sites, directional links, and the 35 km evaluation radius
around Abernathy Mountain. The coverage calculation samples the area inside this
circle. The left **Network** navigator keeps the site list, selected-site
details, and **Viable Links** together. Viable Links lists incoming and outgoing
links that meet the **Visible Link Threshold** in Fade Margin Settings.
**Fade margin** is how many decibels the arriving signal sits above the noise
floor. Click a site to select it,
Ctrl-click to select several, or double-click a list row to center the map. Use
**Edit selected…** to change a site's settings.

![RidgeCast Basic workspace with seven proposed mountaintop sites and directional links on a road map with shaded terrain, Abernathy Mountain selected in Network, and Coverage on the right.](screenshots/planning-workspace.png)

The right **Coverage** workbench counts eligible selected sites. **TX** asks
where a test radio can hear the site. **RX** asks where the site can hear the
test radio. **Two-way** requires both directions to work with the same site.
Set **Default evaluation radius around a site** to control the evaluation
distance for sites that use the default. Then adjust **Hex radius**
between **Finest** and **Coarsest** for that range. A ring around the site shows
the evaluation extent.

Both modes show the test radio modeled at each cell. A fresh network starts
with a waist-height test radio. **Multi-site coverage** appears in Basic and
Advanced when at least two eligible sites are selected. Advanced adds
**Edit test radio**, **Calculation options**, and a **Unique contribution of
one site** checkbox for a single selected network radio.

Selecting sites and changing coverage inputs requests calculation automatically;
check **Results** for progress, evaluated sites, and data gaps. Once RF coverage
is ready, expand **Coverage map key** to read the colors. **Guide** beside the
Coverage heading explains the workflow without leaving the workspace. At narrow
widths, use the **Map**, **Network**, and **Coverage** tabs.

See [Plan your first network](tutorials/plan-your-first-network.md) to start a project, or
[Generate and export coverage](how-to/generate-and-export-coverage.md) to
calculate coverage with your own sites and terrain data.

## Map Layers

Click **Layers** for basemaps, coverage opacity and patterns, and the terrain
overlay. The **Advanced** drawer shown here adds detailed terrain and coverage
appearance, land cover, amateur locations, vector overlays, and data preparation.
**Pin** reserves space beside the map, as shown here; **Unpin** returns the
drawer to a floating window. **Close** gives the space back to the map.
On a smaller window, a pinned drawer floats temporarily to preserve map space.

![Advanced Layers drawer pinned beside the map, showing the Road basemap and an enabled Terrain overlay with Blend set to Multiply.](screenshots/map/layers-pinned.png)

To match this view, choose **Road** under **Base Map** and enable **Terrain
overlay**. In Advanced, expand **Terrain Options** and set **Blend** to
**Multiply**. This example uses **35%** opacity.

The map's **Fit** menu frames sites, their evaluation ranges, or the active RF,
Packet Delivery, or Height Impact overlay. The **Data preparation** section inside **Layers** opens terrain settings and
download tools even when the corresponding overlays are hidden.

See [Planning workspace controls](reference/controls-and-shortcuts.md#planning-workspace)
and [Map views](reference/map-views.md) for the complete controls.

## Edit a site

Select a site and choose **Edit selected…** in Network, or click an already
selected single site again on the map. **Site Parameters** shows identity,
visibility, coordinates, and radio settings. The Advanced editor shown here
also shows the site's shortname and analysis fields. Choose a shared system profile
for reusable defaults, then override individual values for this site when
needed. Expand **Custom Attributes** to record and edit site-specific facts.
Floating windows fit their contents and let you adjust their width;
scrolling appears when a form exceeds the available window height.
**Enabled** controls radio participation. **Hidden** removes a site from the
map and coverage. In Advanced, **Backbone Hub** designates a hub for connectivity
analysis.

![Advanced site editor for Abernathy Mountain, showing its name and shortname, Enabled and Hidden controls, Backbone Hub role, coordinates, and radio-system selection.](screenshots/tools/node-editor.png)

See [Nodes and systems](reference/nodes-and-systems.md) for profile inheritance,
antenna settings, and site overrides.

## Link View Settings

In Advanced, open **View → Links → Link View Settings…** to choose what the map's link
colors mean. Expand a section and select **Use this view**. The example shows
**Connectivity Potential** active, with its color scale, hop retention, and
minimum-potential filter. Other sections show fade margin, distance, and
long-and-strong (fortuity) views; **Hidden** removes calculated link lines.
These settings change presentation for the current session, not the underlying
link calculations or routing. Relative colors compare the links passing the
filters, so their colors depend on the displayed set.

![Advanced Link View Settings with Connectivity Potential active, showing its relative color scale, hop retention, minimum potential, and example scores over the demonstration network.](screenshots/tools/link-view-settings.png)

See [Link View Settings](reference/link-view-settings.md) for the filters,
fixed and relative scales, and worked connectivity examples.

## Fade Margin Settings

Open **Settings → Fade Margin Settings** to set the visible-link cutoff and
the **Good**, **Fair**, and **Marginal** color thresholds. Fade margin is the
predicted signal level above the effective noise floor, in decibels (dB);
higher values mean more headroom. **Smooth coverage colors** blends colors
between the thresholds; turn it off for distinct bands. The separate
**Best Unit Threshold**, shown in Advanced, sets the minimum margin a site needs to compete to
serve a map cell in Best Unit mode, selected as **Best serving site** under
**Multi-site coverage** when at least two eligible sites are selected.

![Advanced Fade Margin Settings showing the visible-link threshold, smooth coverage colors, Good, Fair and Marginal thresholds, and the Best Unit threshold.](screenshots/tools/fade-margin-settings.png)

See [Coverage modes and quality bands](reference/coverage-modes.md) for the
meaning of these settings.

## Radio Systems Manager

Open **Edit → Radio Systems Manager** to manage shared radio and antenna
profiles. The manager lists profiles with transmit power, antenna gain, and
antenna height. Expand a profile to edit its settings, or choose
**Add New System** to create a blank custom profile. The four built-in starter profiles are
**Basic - Single-Story**, **Moderate - Second Story**, **Tower**, and
**Pocket Node**; choose **Add Built-in System…** to add one of those starters to an existing
network. Sites assigned to a profile
inherit its defaults unless they override a value in the site editor.

![Advanced Radio Systems Manager listing all four starter profiles, including Pocket Node, with their transmit power, antenna gain and antenna height, a Guide button, Add Built-in System and Add New System.](screenshots/tools/systems-manager.png)

See [Nodes and systems](reference/nodes-and-systems.md) for profile
inheritance and node overrides.

## Help beside the tool

Use **Guide** in Network, Coverage, Layers, or a substantial tool to open a
floating help window alongside the panel. New tool guides stay closed until requested and have
independent optional auto-show preferences. Closing the tool also closes its
guide. Small dialogs use tooltips and inline help.

![Basic Coverage guide beside the workspace, explaining site selection, TX, RX, two-way coverage, presets, default radius, and automatic calculation.](screenshots/guides/coverage.png)

See [Use the in-app guides](how-to/use-companion-guides.md) for guide locations
and how dismissal and saved preferences work.
