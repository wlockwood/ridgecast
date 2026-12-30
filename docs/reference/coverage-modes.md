# Coverage modes

Coverage evaluates a configured **Test Node** at cells around one or more
selected radio nodes. The Test Node is the hypothetical radio at the far end of
each map cell. In **Advanced**, configure its power, receiver sensitivity,
antenna, height, and system loss under **Coverage → Edit test radio**. Both
modes use the project's saved Test Node. In Basic, expand **Default test radio**
or **Custom test radio** to inspect its effective settings. A larger fade margin in dB means more
modeled headroom above the effective noise floor.

## Fade margin settings

In either interface mode, open **Settings → Fade Margin Settings** to set
**Visible Link Threshold (dB)**, the color band thresholds, and **Smooth coverage
colors**. **Advanced** adds **Best Unit Threshold (dB)** for coverage ownership.
Drag the visible-link filter to see which links appear on the map. Type the
Good, Fair, and Marginal cutoffs in dB. The color scale shows how the cutoffs
divide the fade-margin range into grades.

**Smooth coverage colors** is enabled by default and saved with the network.
Each hex keeps one solid fill, interpolated between orange at **Marginal**,
yellow at **Fair**, and green at **Good**. Below Marginal, the fill blends toward
red, reaching red 10 dB below that threshold; at or above Good it stays green.
Turn the toggle off to restore distinct green, yellow, orange, and red bands.
Smooth mode interpolates in a perceptual color space to give more even-looking
transitions between the same anchors. It preserves each hex's opacity and does
not blur neighboring cells or soften the coverage cutoff.
Equal thresholds collapse a transition, with the stronger color taking priority
at the shared value.

Smoothing applies to coverage colored by fade margin, including **Strongest signal / fade margin** (`Max Fade Margin`) and **Unique contribution of one site** (`Unique Coverage`), and the colors carried into exported maps. It does not change predicted margins, coverage quality counts, visibility rules, **Best serving site** (`Best Unit`) owner colors, or **Coverage redundancy** (`Redundancy`) colors. Color calculation happens on the
coverage worker; panning and zooming use the same cached geometry in either mode.

Good and Fair include values exactly at their thresholds. Marginal includes
values strictly above its threshold but below Fair; values at or below Marginal
count as Poor unless they also meet Fair or Good. With distinct thresholds, a
hex exactly at Marginal still counts as Poor when smoothing makes it orange.

## Visual settings

Both interface modes offer **Use Patterns (Colorblind)** and **Opacity** under
**Layers → Coverage appearance**. **Advanced** adds **Blend**, **Blur Radius
(Heatmap)** (0 to 20), and **Min Cluster Size** (1 to 20). Blur and cluster size
both default to 1.
Blur Radius averages fade margins over visible coverage hexes within the
selected number of steps, then colors each hex from that averaged margin using
the configured smooth scale or discrete bands. For multi-node ownership and
Redundancy, blur averages the category colors instead. It also averages the
opacity of the visible hexes. Hidden hexes stay hidden at every radius.
**Opacity** applies to all coverage directions and questions, including owner
colors. Both blend modes use the same fill opacity. At 100%, **Normal** paints
solid fills over the basemap and **Multiply** tints the basemap at full
strength, preserving map detail. At 0%, both hide fills and patterns.
Missing-terrain markers and lower packet delivery probabilities use relative
transparency.

A radius of 0 displays each hex's own prediction. Min Cluster Size counts
visible coverage hexes that share edges and hides small groups before applying
blur. For example, at 2 a lone hex is hidden and a pair sharing an edge stays
visible. At 1, all visible groups are kept. Both controls use the grid actually
calculated, including any automatic increase in hex size. They affect the
display and leave raw predictions and coverage statistics unchanged. These
settings are saved with the network.

## Evaluation range and cell size

Both interface modes offer **Default evaluation radius around a site**, the
default range around each evaluated radio. The **Hex radius** measures from
cell center to corner. Neighboring centers are √3 times that radius apart in
the grid projection, so a 50 m radius gives about 86.6 m between centers.
Actual ground spacing varies with latitude and direction.

Angular step applies only to Radial Sweep, where smaller steps place more rays.
The range, hex radius, angular step, number of radios, data availability, and
model all affect runtime. Halving the hex radius roughly quadruples the number
of cells for the same area.

The **Hex radius** slider shows the whole-number radius used for the full map.
Drag the slider or click the value above it to enter whole meters or feet, then
press **Enter**. The **Finest** and **Coarsest** limits follow the evaluation
range. They also account for the radios, range overrides, and cell budget for
the active full calculation. The radius moves within the new limits when the
range changes. **Finest** can reach 1 m on small runs. The full-map budget is
250,000 cells before any additional limit for comparison modes.

**Results → Map cell radius** shows the radius on the completed map.

## Algorithms

In **Advanced**, open **Coverage → Calculation options** to choose the
algorithm and set the Radial Sweep angular step.

Both modes use the project's saved algorithm for full calculations. With ITM,
**Settings → Use Real-Time GPU Drag Preview** can use **Radial Sweep** for an
eligible drag preview. Two-way coverage uses the CPU. **Results → Run details**
identifies the algorithm, backend, and effective grid for a completed run.

| Algorithm | Behavior |
| --- | --- |
| **Vertex Grid** | Evaluates a hexagonal grid for continuous output. |
| **Radial Sweep** | Casts rays outward. It is faster, but gaps can appear at long range where rays diverge. |

## Direction

All three directions are available in both interface modes.

| Direction | Question answered |
| --- | --- |
| **TX** | `selected node → Test Node`: where can the selected node or nodes be heard? |
| **RX** | `Test Node → selected node`: from where can the selected node or nodes hear the Test Node? |
| **Two-way** | Both directions must qualify through the same serving site. Each site's margin is its lower TX/RX margin; the best qualifying site wins. |

TX and RX results differ when power, antenna gain, height, or receiver noise is
asymmetric.

Two-way mode shares terrain, land-cover and clutter preparation for TX and RX
on the CPU, evaluates each directional budget, and retains distinct directional
cache identities. It joins margins by serving site and cell
before merging. A good downlink from site A plus a good uplink to site B does
not create two-way service. Raw margins for both directions, failures, and
missing-direction values remain available in retained artifacts and GeoJSON.
Missing terrain remains unavailable, and ownership/statistics use the combined
margin. The job publishes completion only after both directional runs finish.

## Merge and display modes

**Coverage → Multi-site coverage** appears in Basic and Advanced when at least
two eligible sites are selected. It offers strongest fade margin, best serving
site, and redundancy. **Strongest signal / fade margin** is the default for a
single site.

| Coverage mode | Internal name | Availability | Meaning |
| --- | --- | --- | --- |
| **Strongest signal / fade margin** | **Max Fade Margin** | One or more nodes | Each cell shows the strongest fade margin from any evaluated node. |
| **Best serving site** | **Best Unit** | Multiple nodes | Each cell is colored by its strongest serving node. Retains per-node serving margins. |
| **Coverage redundancy** | **Redundancy** | Multiple nodes | Each cell is colored by how many evaluated nodes qualify. Retains per-node serving margins. |
| **Unique contribution of one site** | **Unique Coverage** | Single-site checkbox in Advanced | Evaluates that node against the rest of the enabled, visible radio network, then shows its exclusive cells. Retains per-node serving margins for the evaluated nodes. |

Changing the selection or coverage settings requests a calculation automatically.
After RF coverage finishes, open **Coverage map key** under **Results** to see
the current colors and, for redundancy, their site counts.

The **Best Unit Threshold (dB)** (default 10 dB) is an absolute minimum fade margin
for **Best serving site**, **Coverage redundancy**, and **Unique contribution of one site**, not the difference between a winner and runner-up. The
Marginal threshold also affects visible and counted coverage.

Eligible sites include enabled, visible network radios and selected FCC
amateur-license locations. **Unique contribution of one site** requires exactly
one selected network radio and no selected amateur locations. RidgeCast uses
strongest signal when the saved choice is unavailable. A qualifying selection
restores the saved comparison.
Use **Strongest signal / fade margin** (Max Fade Margin) for that site's total map;
its whole-image export stats card can show area and loaded WorldPop population.
Unique Coverage shows what that site alone contributes and evaluates other
network nodes as comparisons. For network service analysis, use
[**Solve together**](network-analysis.md#solve-service-coverage-together)
to include hidden radios, or unhide them and calculate full **Two-way**
coverage for all enabled radios. Every display merge retains both margins
per site in this direction.

Coverage is cached persistently per node. Adding a node to a selection normally
calculates only that node; removing a node normally calculates nothing. Changing
radio inputs, propagation settings, range, or resolution can invalidate the
affected cache entry. A wide merged result can be drawn on a coarser grid than
the individual cached node results to remain within the display cell budget.

See [Coverage maps](../concepts/coverage.md) for interpretation and
[Generate and export a coverage map](../how-to/generate-and-export-coverage.md)
for a task-oriented procedure.
