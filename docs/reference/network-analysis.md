# Network-analysis commands

Switch the menu-bar toggle to **Advanced** for the **Analysis** menu and the
analysis map shortcuts on this page. In **Basic**, use **Settings → Recalculate
All Links & Coverage** to refresh eligible links and coverage when no
calculation is running.

Channel planning, **Repeater Conflicts**, **Compare Builds**, **Traffic
Simulation**, **Field Evidence**, **Drive Test** and **Waev Comparison** need
**Experimental** mode. See
[interface modes](controls-and-shortcuts.md#interface-mode-basic-advanced-and-experimental).

## Channel and tone planning

> **Experimental.** Switch to **Experimental** mode to use this. Verify its results before acting on them.

In **Analysis → Channel & Tone Planner**, set the first and last carrier in
MHz and the spacing in Hz. Equal endpoints specify one channel. Add more
ranges as needed. Choose the adjacent-channel threshold and fallback radius.
Optionally add access tones or codes. An empty tone list preserves access.
Use only frequencies and codes appropriate for your equipment and authorization.

**Preview** compares the existing assignments with the proposed ones.
Check the co-channel, adjacent and shared-access pair counts, then review
each change. **Apply Plan** changes the entire local network in one undo
step and refreshes links. Fixed locks and followers stay in place.
Check reachability again because separating fixed peers can break routes.
Repeater retuning preserves the signed input offset and stores an override
on the affected radio. Other users of a shared system keep their settings.

Use the same pool in the CLI or MCP. For example, in PowerShell

```powershell
$pool = '{"channels_hz":[915000000,916000000],"tones":[{"Ctcss":885},{"Dcs":23}],"radius_km":20,"adjacent_hz":12500,"lock":[1]}'
ridgecast-cli channels network.ridgecast --offline --pool $pool --json
```

Replace the example lock ID with an active radio ID. Add `--out copy.ridgecast`
to save a separate network. MCP `plan_channels` takes `session_id`, the
`pool` object and optional `apply`. Poll `job_status`. Applying changes the
session in memory. Solve links again before analysis and use `save_network`
to persist. Both accept `sub_bands` with integer `start_hz`, `end_hz`
and `step_hz`. CTCSS uses tenths of a hertz and DCS uses displayed digits.

## Network health

**Network Health → Repeater Conflicts** screens common channels using
[directional grid overlap or distance](../how-to/coordinate-repeaters.md#look-for-conflicts).

In Experimental mode, **Network Health → Radio Checks (experimental)** compares power, LoRa traffic and hop
budgets. Power and airtime need only one active radio. Each radio is checked at its own configured frequency. For hop counts,
calculate links and select one destination. See [Radio checks](radio-checks.md).

Graph analyses generally require at least two enabled radio nodes and a completed
calculation of the current directed link graph. A completed calculation with zero
viable links can still report disconnected sites. The menu tooltips list each command's prerequisites and explain
why unavailable commands are disabled. Graph results appear in **Analysis
Results**, record their assumptions, and are marked stale when the network
changes. Transmitter Height Impact uses its own comparison window.
Open **Analysis → Analysis Results** to set assumptions before a run. To compare
routes, select two radios and choose **Analysis → Routes → Independent Routes**.
In the node editor's **Risk Groups**, give sites sharing a tower, power source,
or other failure domain the same label. Shared-risk independence uses those
authored labels; missing labels cannot reveal an unrecorded common failure. See
[Independent Routes](../concepts/network-analysis.md#8-is-the-redundancy-real).

The analysis **Minimum usable link margin** is separate from the map's **Visible
Link Threshold**. A link can be hidden on the map yet still be used by analysis
if it meets the analysis threshold.

Large analysis result tables and lists use pages of 100 rows. Paging does not
change whole-result summaries or CSV output. The N-1 sweep prepares its severity
ranking in the background; its CSV includes every row in failed-node order,
independently of the displayed page. **Copy report JSON** includes the saved
assumptions, result warnings and the source and destination for route searches.

| Command | Result | Additional requirements |
| --- | --- | --- |
| **Backbone Connectivity** | Two-way, downlink-only, uplink-only, or disconnected state and hop distance from a hub | At least one Backbone Hub |
| **Critical Nodes / Articulation Points** | Nodes and links whose loss splits the network, including backbone-service impact | At least one Backbone Hub |
| **Single-Node Failure Sweep (N-1, experimental)** | Ranking of individual site failures by impact. Experimental mode only. | At least one Backbone Hub; qualifying coverage adds population columns |
| **Shared Dependency Outages (experimental)…** | Simultaneous failures by dependency or as one joint incident. Experimental mode only. | A Backbone Hub, selected active risk groups, current links and two-way coverage of all enabled radios together |
| **Best Route** | One route under the selected objective and its limiting factors | Exactly two selected nodes |
| **Best 5 Routes…** | Up to five distinct routes, ordered by fewest hops or highest estimated reliability chosen in the dialog | Exactly two selected nodes and calculated links |
| **Independent Routes** | Edge-, node-, or shared-risk-disjoint paths | Exactly two selected nodes |
| **End-to-End Throughput** | Multi-hop throughput estimates | Exactly two selected nodes and a nonzero assumed PHY rate |
| **Simulate Selected Node Failure (experimental)** | Service effect of losing one chosen site. Experimental mode only. | At least one Backbone Hub and exactly one selected node |
| **Population Service** | Coverage cells and population lost with a selected node | Backbone Hub, one selected node, and qualifying coverage |
| **Reports…** | Per-node rankings by population or area covered, with custom headings and HTML export | An active, completed full coverage run with one evaluated radio, or a multi-radio run that retains per-node margins. See [Coverage report prerequisites](#coverage-report-prerequisites). |
| **Waev Comparison (experimental)…** | Directional signal and observer noise comparisons, and a bounded search for site settings that fit measured RSSI | Waev RF dataset, matched stations, and a completed link calculation. See [Compare Waev observations](../how-to/compare-waev-observations.md). |
| **Critical Facility Service** | Named facility status before and after a selected node failure | Backbone Hub, one selected node, and saved/imported facility inventory; RFPoint facilities require receiver settings and available RF data |
| **Compare Builds…** | Baseline, singles and pairs within a two-kit budget | 1–10 selected willing hosts and all-radio two-way coverage. Connected service also requires current links and a Backbone Hub |
| **Rank Candidate Sites (legacy)** | Independent coverage, population, resilience, route and facility gains | A noncandidate Backbone Hub and selected calculated candidate nodes; coverage/population, route pair and inventory enable their respective dimensions |
| **Transmitter Height Impact** | Gained, lost, and net covered area between two heights, area (optionally population and link counts) by height, or an animated GIF or self-contained web page across a height range | One enabled, visible radio selected in **Transmitter**; a loaded population raster for population |
| **Packet Delivery…** | One-way three-stage RX delivery probability across all covered repeater hexels, a single target point, or a drawn target circle | Valid origin coordinates or enabled radio node (`Marker` excluded); pre-calculate links for multi-hop Stage 2 repeater relaying (plus target coordinates/circle for Two-Point modes) |

Absent inventory reports unavailable; an explicitly empty inventory reports zero
facilities. An unavailable RF path produces an unknown facility status, never a
successful service claim.

Graph analyses require nodes with at least one enabled **Backbone Hub** for
hub-relative checks (mark hubs in the node editor), completed **Two-way**
coverage for all enabled radios under any display merge for service and
population columns, **Risk Groups** for shared-risk
disjoint paths, and selected non-hub network nodes (already modeled and
link-calculated) when running **Rank Candidate Sites**.

## Solve service coverage together

A calculation for just one candidate misses the baseline radios. You can still
check the graph, including which sites lose a route to a hub. To measure the
coverage or population affected, open **Analysis → Analysis Results**.

1. Expand **Preview sites and ranges**. Check the locations and radii of
   every enabled radio, including hidden radios and the candidates. The
   calculation uses the full area within those ranges, even outside the map view.
2. Choose **Solve together**. RidgeCast calculates two-way coverage using
   the current test radio and grid settings. **Cancel solve** keeps your
   previous results. Your map selection, overlay and coverage settings stay
   in place throughout.
3. Choose **Re-run** or pick a command from **Run an analysis**. The
   analysis uses the completed calculation until the network, coverage
   inputs, data or map calculation changes. If paths are still missing,
   check local terrain. Population totals also need population data for
   the study area. Facility service needs an inventory under **Assumptions**.

If you see **Checking land-cover data**, leave the calculation running.
RidgeCast keeps the previous report visible while it checks the cache.
If the inputs still match, the new result appears automatically. If the
report becomes **stale**, check the changed inputs before you run it again.

### Reading service results

**Study cells** cover the retained grid. **Evaluated** counts cells with a
known verdict both before and after the change. The remainder are unknown.
The area in km² covers confirmed changes at the actual hex radius. A
**≥** value is a lower bound. Only confirmed changes contribute population.

For three affected cells with population estimates of 0, 12 and one missing
sample, the report shows at least 12 people, two cells sampled and one
missing. Three measured zeros give 0. Three missing samples give
**Unavailable**. Load population tiles for the affected area and re-run.
For missing radio paths, check terrain and use **Solve together** first.

CSV schema 2 leaves unavailable exact totals blank. Read `coverage_status`,
`population_status` and `facility_status` alongside `affected_cells`,
`known_population` and `facilities_affected`. The first row carries the
study's contributor and omitted ID lists. Use `failed_node_id` to distinguish
sites with the same display name. The `baseline_sites` and `surviving_sites`
columns list serving project IDs separated by semicolons. These IDs stay
the same when you reorder nodes. Facility detail rows repeat the
same failure summary, so count it once. JSON includes the study extent,
direction, radio IDs and calculation receipt in `service_study`.

When a new solve finishes, RidgeCast marks earlier results that use
coverage as **stale**. If one of those analyses was running, run it again
to use the new coverage. Graph-only results stay current.

For failure or service impact, select one enabled radio. A marker cannot
fail as a radio. For ranking, select 1–512 distinct radios and keep hubs
out of the selection. Set both route gain endpoints outside that selection
or clear both to omit route gain.

## Polygon service area

To measure service inside a district, [import a polygon layer](../how-to/import-overlays-and-export-gis.md)
from GeoJSON, KML or KMZ. Open **Analysis → Analysis Results** and
[solve coverage together](#solve-service-coverage-together). Expand **Polygon
Service Area**, choose the **Service boundary** layer and click **Summarize
area**. The calculation uses every polygon in the layer even when hidden.
It ignores points and routes. Reload an unavailable reference or embed it
before running. You can cancel without losing the last accepted report.

A cell is served when any enabled contributor meets the effective margin in
both directions with the test radio. This measures local RF service and
doesn't require a route to a hub. Set the minimum margin under **Assumptions**.
The solver rounds it to tenths of a dB. Compare the requested and effective
values beside the button. JSON includes the layer ID and geometry digest,
receiver height, contributor IDs, coverage extent and calculation receipt.

Overlaps count once. Holes remove area unless another polygon covers them.
Each boundary cell contributes only its intersecting ground area. **Served**,
**Unserved**, **Missing evidence** and **Outside the grid** add up to the
union within the larger of 0.000001 km² and one billionth of the union.
Missing evidence means incomplete paths could change a verdict. Ground
outside retained cells is unknown. Known population uses the clipped
fraction of each available cell sample, assuming uniform density. Check the
area missing population data before interpreting the estimate. The facility
count uses inventory coordinates, including the outer boundary and excluding
hole boundaries. A facility in overlapping parts counts once. Its inclusion
doesn't establish service at that point.

The model uses straight edges between vertices in a spherical cylindrical
equal-area projection (radius 6,371.0088 km). Longitude wraps across the date
line. Use latitudes within ±85° and a longitude span up to 10°. Keep the
overlay to 100,000 features or fewer, including points and lines. Remove
unneeded features or split the source into smaller layers to meet this cap.
Changing the coverage grid has no effect on the feature count. Other limits are
1,024 polygon vertices including repeated closing points, 4,096 vertices plus
edge crossings, 16,384 trapezoids and 2 million candidate cell intersections
after filtering by latitude. Simplify complex boundaries or use a coarser grid.
Rings close automatically. Fix self-intersections and keep holes strictly
inside their exterior, separate from each other.

## Coverage report prerequisites

An active, completed full run with one evaluated radio supports reports for any
applicable coverage question. For multiple evaluated radios, the run must
retain per-node margins. Calculate **Two-way** coverage or use **Best serving
site**, **Coverage redundancy**, or **Unique contribution of one site** when
the selection supports that question. Unique contribution starts with one
selected network radio and no selected amateur locations. The run can evaluate
additional radios for comparison. See [Create coverage
reports](../how-to/create-coverage-reports.md).

## Desktop entry points

Most commands live under **Analysis → Network Health**, **Analysis → Routes**, **Analysis → Failure & Service Impact**, and **Analysis → Planning**:
With exactly two eligible radio nodes selected and links calculated, choose
**Analysis → Routes → Best 5 Routes…** or right-click the map and choose **Find
Best 5 Routes**. In the dialog, choose **Fewer links** or **Most reliable**,
then click **Find Paths**.
Distinct routes may share nodes and links; use **Independent Routes** when you
need disjoint alternatives. Other immediate analyses run with the assumptions
already set in **Analysis Results**. **Analysis → Planning → Site Finder** scans
potential locations rather than ranking existing candidate nodes.

**Analysis → Packet Delivery…** (also under **Analysis → Routes → Packet Delivery…**
and map right-click **Packet Delivery**) opens a standalone one-way workbench separate
from **Analysis Results**, with its own settings under **Grid & Link Reliability Settings**
(defaults: `Min Fade Margin = 0.0 dB`, `Min Hop Success = 0%`, `Max Hop Success = 99%`, logistic `Midpoint = 3.0 dB`,
`Steepness = 1.0`). It supports three scopes: **Network-Wide Map**, **Two-Point: Single Point**,
and **Two-Point: Target Circle**. All three scopes produce **Summary**, **Nodes & Ingress**,
and **Covering Repeaters** tabs plus worker-prepared **Copy as CSV** and **Copy report JSON**
exports. **Single Point** and **Target Circle** also offer **Routes** to inspect individual paths.
**Network-Wide Map** and **Target Circle** paint a toggleable probability hexel
overlay with hover and **Details at Point** breakdowns.
Right-click an enabled radio node or empty map space for **Packet Delivery →
Set as Packet Origin**, **Set as Target Point**, or **Center Target Circle Here**.
See [Estimate end-to-end packet delivery probability](../how-to/analyze-packet-delivery.md).

## Assumptions

The **Analysis Results → Assumptions** controls:

- **Minimum usable link margin** (dB fade margin cutoff, default `0 dB`)
- **Required service direction**: downlink, uplink, or both (two-way)
- **Assumed PHY rate** (kbit/s; includes MeshCore, Meshtastic LongFast, and APRS presets; `0` = unavailable)
- **Route objective**: fewest hops, best margin, most reliable, or lowest latency
- **Route-independence definition**: edge-disjoint, node-disjoint, or shared-risk-disjoint
- **N-1 sweep scope** supports all enabled nodes, backbone-connected nodes, or Fast N-1. Fast N-1 checks articulation points and backbone hubs on symmetric networks. An accepted one-way link between enabled sites expands it to every enabled node.
- **Exact contention mode** (exact maximal-clique enumeration vs. conservative estimate for End-to-End Throughput)
- Optional uniform assumed delay in ms/hop, including a genuine zero cost
- Named saved profile and candidate dimension weights
- Optional fixed source/destination pair for candidate route-count gains

The profile is stored with the network. Changing assumptions records an undoable
edit and cancels a running analysis. **Copy report JSON** includes the profile
identity, immutable assumptions and result table used by the worker.

Open **Assumptions → Edit directed inputs and facility inventory** to edit the
saved JSON arrays, or **Import facility JSON file…** to import an inventory on a
worker. Validation errors retain the existing inputs. Pair-keyed directed inputs
are independent of calculated links, so recalculation and temporary RF
unreachability preserve them. Undo, save/open, merges and ID compaction preserve
the authored inputs; merging retains the destination network's profile.

```json
[
  {"source_id": 1, "target_id": 2, "channel_id": "planning-channel-A",
   "radio_id_from": "radio0", "radio_id_to": "radio0",
   "phy_rate_bps": 1200, "latency_ms": 4.5,
   "latency_provenance": "measured round-trip / 2, 2026-10-01"}
]
```

Explicit directed labels override the contention grouping. RF calculations
use the compatible radios’ channel. Different tones on one carrier still contend. Radio labels are scoped by node and cannot make a
shared endpoint full duplex. Missing channels conservatively contend. An omitted
rate or delay uses its global fallback. Rate zero explicitly means unknown.
Without an explicit delay, the transmitter's [LoRa packet timing](radio-checks.md)
supplies airtime plus extra delay. Delay zero is a genuine cost. Remaining
unknown delays stay unavailable and cannot act
as zero-cost shortcuts. Negative and nonfinite values are rejected by editors.

### Authored facility inventory

A facility array uses stable IDs, names and latitude/longitude in degrees:

```json
[
  {"id":"hospital","name":"Community Hospital","lat":47.676,"lon":-122.355,
   "service":{"mode":"graph_node","node_id":2}},
  {"id":"shelter","name":"Emergency Shelter","lat":47.669,"lon":-122.384,
   "service":{"mode":"rf_point","two_way":true,
              "receiver":{"id":0,"lat":0,"lon":0,"antenna_height_agl":2,
                          "tx_power_dbm":20,"rx_sensitivity_dbm":-110,
                          "antenna_gain_dbi":0,"system_loss_db":0}}}
]
```

GraphNode service follows the attached node's reachability under the selected
policy and direction. RFPoint uses the explicit receiver profile at the outer
facility coordinates (so placeholder `"id":0,"lat":0,"lon":0` fields inside
`"receiver"` are ignored and overwritten with the facility's coordinates): an enabled backbone-connected site must meet the minimum fade
margin. With `two_way:true`, both directional budgets must pass for that same
site. The receiver may select a saved `system_id`; missing systems/terrain report
unknown. Facilities CSV preserves named IDs, baseline/failure statuses and
unavailability reasons. `null` means no inventory; `[]` is an authored empty one.

Candidate ranking excludes every candidate from the baseline, then adds each
one separately. The fixed target set is enabled noncandidate nonhub RF nodes.
Resilience gain is the reduction in total backbone-disconnected surviving targets
across identical single-baseline-node failures. Route gain is an exact
node-disjoint count change for the selected pair. Facility gain counts known
unserved-to-served transitions. Local footprint gain counts the candidate's
own two-way coverage outside the served baseline, even for an isolated site.
Check its backbone column before choosing a site. Each included dimension is
normalized against its best candidate. If any candidate's gain is unknown,
that dimension has no normalized score for any candidate. You can still
read the known raw gains. If a weighted coverage, population or facility
input is incomplete, composite scores are withheld and rows appear in
ID order. Supply the data or set an unwanted dimension's weight to zero.
Omit both endpoints to exclude route gain. The worker is cancellable and limited to 512 candidate sites per run.

Per-link success probability is derived from fade margin by a logistic curve; it
is not a measured reliability value. Throughput is based on the assumed PHY
rate. When a required input is unavailable, RidgeCast reports it as unavailable
rather than substituting zero.

## Compare builds

> **Experimental.** Switch to **Experimental** mode to use this. Verify its results before acting on them.

Expand [Saved alternatives](../how-to/create-and-configure-a-network.md#save-and-review-build-alternatives)
to keep a selected row with your reasons, review its site edits or export a
separate copy of the proposed network.

Use **Analysis → Planning → Compare Builds…** to ask which one or two hosts
could bring the most cells, residents or facilities into service. A pair can
complete a relay chain even when neither site helps on its own.

1. Include every prospective site as an enabled repeater alongside the
   existing network. Only include willing hosts. Check permissions separately.
   If using placement checks, load the relevant vector layers before solving.
2. For connected service run **Analysis → Recalculate → All Links**. For
   either mode [solve two-way coverage together](#solve-service-coverage-together)
   for all enabled radios. Repeat those steps after changing hardware or
   propagation settings.
3. Select one to ten proposals on the map, even for a zero-kit budget.
   An empty selection cannot start a comparison. The baseline excludes
   every selected repeater. Every other enabled radio remains in the baseline,
   including hidden radios. A Backbone Hub cannot be a proposal.
4. Choose a maximum of zero, one or two kits. Zero shows the baseline alone.
   With two kits and ten proposals the table has up to 56 rows. Use **Connected
   service** for paths to the backbone in the selected direction. For a
   network without a hub, choose **Local service**, which skips inter-site
   links. Only repeaters forward traffic or serve cells.
5. Optionally configure [placement constraints](../how-to/find-and-validate-a-site.md#placement-constraints)
   in Site Finder and select **Use Site Finder placement constraints** in
   Compare Builds. This starts off. It checks the selected radios at their
   exact coordinates and resolved antenna heights above ground.
6. Choose a gain to rank by and click **Compare builds**. This runs on a
   snapshot and leaves the project unchanged. Ties favor fewer kits, then
   lower site IDs. If any option lacks a complete measurement for that
   objective, the table stays in kit and ID order. A ≥ figure is a lower
   bound. Missing population or inventory appears as unavailable.

When screening is on, **Excluded** identifies a failed rule. **Needs review**
identifies missing required evidence, such as local terrain for a slope
check. Neither enters the ranking. Both stay out of the baseline. A proposal
inside a hole in the only allowed polygon fails the area test. Selecting
a site provides no evidence of permission. Only exact matches to a declared
willing host point count. Without a host layer, **Require confirmed permission**
leaves the baseline alone. With that requirement off, other limits can still
pass while permission remains unverified.

For one kit and two sites or two kits and two shortlisted pairs, open **Sensitivity** to
[test which assumptions reverse the choice](../concepts/connectivity-priorities.md#test-which-assumptions-reverse-a-choice).
Keep all 3–8 proposed hosts selected when testing pairs. This command
runs independent Full CPU checks from the project radios. It requires
placement screening off and, for pairs, no active Site Finder rules.

Both kit limits apply. For example, two sites priced at 60 each can each
qualify under a budget of 100, but their pair costs 120 and is excluded.
The JSON report records the limits and layer IDs, a digest of the settings
and relevant geometry, terrain revisions, eligible site IDs and individual
decisions. It omits the layer geometry and file paths. After changing rules,
relinking a layer or updating terrain, rerun the comparison. A stale result
loses its map preview. Check permission and the final installation on site.

**Cells +** counts newly served cells once, including those served by existing
sites that regain a hub path. **Local +** counts the proposals' own footprint
outside baseline service even when isolated. **Cells −** counts lost service.
**Gaps** counts known unserved cells after the build. **Same** includes both
unchanged service and unchanged gaps. **Unknown** means a missing path prevents
a definite comparison.

Select a row to replace coverage shading with gained, lost, same and unknown
cells. Zoom in when prompted. Select it again or close Analysis Results to
restore coverage shading. Keep the JSON export alongside the CSV summary.
The JSON records qualified totals, contributors, settings and study
identities, including the connected link check.

The study supports networks of up to 512 nodes. In addition to the coverage
evidence limit it reserves up to 64 MiB for comparison masks, grid copies
and the map index. A coarser grid reduces memory use.

Connected comparisons and shared dependency outages recheck every compatible
link direction against the current cached terrain and surface data. The
study margin applies to both links and handheld service. It must meet or
exceed the graph's retention cutoff. If it falls below the cutoff, raise the
study margin or lower the cutoff and recalculate all links. If evidence is
missing or the graph differs, check local data availability, recalculate
all links, then refresh two-way coverage. The check cannot fingerprint
coarse global obstruction data. Disable that option before recalculating.
A saved graph alone is insufficient.

These two studies use the unrounded link margin. A 4.96 dB link fails a
5.0 dB requirement even if its displayed value rounds up. If reducing the
precision of a link would change this decision, choose another study margin.

Each receiving radio needs a complete noise floor. If the requested
atmospheric term is unavailable, check the frequency and atmospheric settings
or supply a compatible measured total noise floor. Recalculate links and
two-way coverage. If data sources change during a study, wait for updates
to finish, refresh coverage and any required links, then run it again.

Build comparisons and shared outages use the same propagation and clutter
settings for all facility paths. Each job checks the coverage source files
again before reporting results. The job normally scans the terrain and
land-cover directories once for all contributing radios. If the inventory
exceeds its 8 MiB limit or cannot be built, the job scans separately for
each radio. It also checks each radio’s measured surfaces. Large caches can
take longer to check. The job reuses the existing coverage masks.

Results reuse fixed pairwise links and service masks. They omit traffic and
interference changes between builds. Verify finalists independently before
making a deployment decision. The separate legacy weighted ranking still
accepts up to 512 candidates.

## Shared dependency outages

> **Experimental.** Outage tests are available in Experimental mode.

**Network Health → Shared Dependency Outages (experimental)…** opens a membership preview.
Select 1–64 distinct, case-sensitive groups. The preview includes active
radios on a shared physical site under `ridgecast:site:<id>`. Each label
can be up to 256 bytes and the study accepts up to 32,768 assignments.
Disabled radios and markers are excluded. Hidden active radios participate.
The summary counts unlabeled radios, blank assignments and duplicates by
radio. A label on every radio cannot guarantee all dependencies were entered.

Outages use the [connected link check](#compare-builds) on up to 512 enabled
nodes. Each row starts from the same named baseline. **One joint incident** removes
the union of selected groups in a single calculation. Only repeaters forward
traffic and supply radio coverage. A user radio can still be an endpoint or
hub. Two-way service requires both a path from a surviving hub and a path
back to a surviving hub. Losing the last hub removes connected service.
Isolated radios exclude failed sites and sites already disconnected.

Loss totals use the same grid in every row. Unknown cells and facilities
are reported separately. A ≥ value is a lower bound. CSV includes a JSON
map of each incident's group names to stable node IDs. The version 1 JSON
outage report includes every group, assignment issues, surviving hubs and
link, grid, population and facility evidence identities.

See [Analyze network resilience](../how-to/analyze-network-resilience.md) and
[Network analysis](../concepts/network-analysis.md).
