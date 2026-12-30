# Find and validate a candidate site

Site Finder ranks hypothetical transmitters across a search area. Use it to
build a shortlist, then validate sites with ordinary Coverage, surveyed heights
and installation/access information.

## Quick start

1. Frame the map and open **File → Export → Analysis Results → Site Finder
   Results…**. In Advanced you can also choose **Analysis → Planning → Site
   Finder**.
2. Read the **Companion Guide**, then dismiss it. **Guide** reopens it.
3. **Lock current area** keeps the footprint while you pan. **Show boundary**
   fits the map to it; an unlocked scan uses the current view.
4. Choose **Scan tile radius** and an objective: Geographic coverage, Population,
   or Target points. For Population, check or load the country data. For Target
   points, add the nodes or points to serve; see [Target points](#target-points-objective).
5. Check the transmitter and receiver assumptions against the radios you plan to
   use. The **Basic TX / Pocket RX** baseline is a starting comparison. Target
   radio nodes use their own radio settings; map points and markers use the
   reference receiver profile. Choose **Two-way** to check both paths between
   each candidate and each target.
6. Under the panes, click **Full quality · …** for the captured CPU propagation model, or
   **Fast · …** for an approximate scan across CPU workers and available GPUs.
   Fast is useful for exploration; validate promising candidates with Full quality.
   Target points always uses Full quality.
7. Select candidates to center the map on their evaluated origins, hover scores
   for the calculation and pin useful sites with the star.
8. Adjust **Neighborhood / Jealousy** to spread the shortlist without repeating
   propagation. Validate promising sites with ordinary CPU Coverage (`Strongest signal / fade margin`).
   Use [ordinary Coverage](generate-and-export-coverage.md) to see whether a
   promising candidate can serve the area around those targets.

Wide windows have controls and results side by side; narrow windows use
**Controls / Results** tabs. The window fits its visible content up to the
available screen height. Run controls remain below the scrolling panes.
Very small windows allow the whole body to scroll. Controls have explanatory
tooltips, including disabled actions.

## Verify pinned finalists

> **Experimental.** Switch to **Experimental** mode to use this. Verify its results before acting on them.

Use **Site Finder → Results → Full CPU finalists** to compare a proposed
installation with today's network. The comparison leaves the project and
its ordinary Coverage results unchanged.

1. Select a completed scan candidate and click **Pin finalist** under its score.
   This keeps the exact evaluated transmitter location and radio, even if a
   later search or refinement replaces the ranking. An old scan without an
   evaluated origin or transmitter cannot supply a pin. The star still marks
   a favorite for the current scan only.
2. For an existing proposed site, select one enabled repeater on the map
   and click **Pin selected repeater**. A Backbone Hub stays in the baseline.
   **Every pinned repeater leaves the baseline**, including unchecked pins.
   Unpin any installed radio that should count toward today's service. Keep
   at least one enabled baseline radio. The shortlist holds up to ten sites
   and lasts until you close or replace the project.
3. Check one or two pins. Review Coverage's test radio, range, method and grid,
   and Analysis's direction and minimum margin. Connected service requires a
   baseline hub and fresh inter-site links. Choose **Local service** to compare
   repeater footprints without that requirement. Placement constraints in
   Site Finder apply automatically, including combined costs and kit limits.
4. Click **Verify Full CPU**. RidgeCast calculates the baseline, eligible
   singles and eligible pair separately using local data and a common hex grid.
   It reports the requested and effective radius and margin. A wide study can
   require a larger radius for every result. The margin uses tenths of a dB.
   Each radio needs a two-way sample at least 1 m away. If only the radio's
   own cell falls within range, or no grid center does, try a finer grid or
   a smaller study area. If terrain, enabled land cover or measured surfaces
   are missing, prepare the data and retry. A known open-water sample can
   have zero clutter. A missing land-cover sample prevents verification.
   A failed or canceled run or a change of study inputs leaves the previous
   result available as history.
   During a land-cover refresh, RidgeCast keeps the previous result and waits
   to verify a build, show a live preview or accept a finished calculation.
   Review and repin a project site after a radio or location change.
5. Read the number of served cells and the gain and loss against baseline.
   Select a row for green gains, red losses and blue unchanged cells, including
   unchanged gaps. Select it again or close Site Finder to clear the preview.
   Map selection and radio visibility do not change the study.

Scan points and newly served cells have different units. A high score may
cover ground already served or have no route to a hub. Conversely, a small
footprint may connect an entire town. See
[how service changes the ranking](../concepts/connectivity-priorities.md#checking-a-finalist).
Verification still depends on modeled conditions. Confirm actual permission,
access, mounting heights and field performance before installation.

## Placement constraints

To search only where an installation could work, import the relevant vector
layers and open **Placement constraints** in Site Finder. All limits start off.
They apply to this document's Site Finder and [repeater chain](plan-a-repeater-chain.md)
searches. To use these settings for [Compare Builds](../reference/network-analysis.md#compare-builds),
turn on **Use Site Finder placement constraints** there. Map visibility and
styling have no effect.

- Choose **Allowed polygons** for permitted ground. A point must lie in at
  least one allowed polygon outside its holes. **Excluded polygons** take
  priority, including their boundaries. Each polygon layer can contain up to
  1,024 vertices over a longitude span of at most 10°, including across the
  date line. Keep latitudes within ±85°.
- Select **Willing hosts** only for a point layer whose hosts have agreed.
  This replaces the grid with exact points inside the search bounds, up to
  4,096 per layer. Under **Advanced scan options**, use **Height at Hex Center**
  to keep the proposed antenna on the point. Host searches skip refinement.
  The candidate count stays pending until the worker counts distinct points
  inside the search area. Grid size does not affect admission in this mode.
  Without a host layer permission is unverified. **Require confirmed permission**
  keeps unverified locations out of the results.
- Choose **Access lines** and set **Access (m)** to bound approximate straight-line
  distance to the nearest segment of a local road or trail. The line layer
  can contain up to 1,024 vertices. Check physical access and rights of way
  separately. **Slope (°)** estimates the local ground gradient from four
  terrain samples 30 m north, south, east and west of the site. A change to
  loaded terrain or providers invalidates a previous slope check. Wait for
  data preparation to finish, then check the pin or run a fresh scan.
- **Mount height (m)** limits antenna height above its chosen reference.
  Enter **Cost per site** and **Budget** in the same currency. Each independent
  Site Finder candidate uses one kit and one installation. The chain planner
  totals all proposed installations against the same budget and kit count.
  It allows one step of floating-point rounding on the combined total, so
  three installations priced at 0.10 fit a budget of 0.30.

The scan checks both the cell center and the actual sampled antenna position
against the spatial restrictions. Every refinement repeats the checks.
RF scores and neighborhood diversity rank only surviving candidates. A search
above 400,000 candidates or 20 million candidate/vertex checks needs a smaller
area or simpler layer.

Read the placement totals for rejected sites and sites needing review.
Missing required evidence, such as costs or terrain for slope, keeps a site
out of the ranked set. **No feasible placement** means no screened location
passed these inputs. It says nothing about RF service beyond the tested sites.
A stopped constrained search leaves the previous completed ranking in place.

A star saves a point for comparison. Select it to check its actual origin
against the current rules before creating a node. Changing a rule or relinking
a layer makes the old ranking historical. Start a fresh scan to refine it.
Saved scan JSON includes the limits, a SHA-256 digest covering source geometry
and settings, and the decision counts. Restore the corresponding layers and
settings separately after reopening. Verify mounting and permission in person.

## Search options

**Scan tile radius** is the center-to-corner hex radius, not receiver-sample
spacing. Neighbor centers are about √3 times the radius apart. Halving it creates
roughly four times as many candidates. Type a radius in your chosen units or
use **Preview scan tile size** to see how the hex size changes on the map.
The **Evaluation range** is shared with Coverage and accepts 100 m to 500 km.

| Quality | Radius | Automatic refinement | Land-cover clutter |
| --- | --- | --- | --- |
| Fast | 200 m | 0 levels | Off |
| Balanced | 100 m | 1 level | On |
| Detailed | 30 m | 2 levels | On |

Quality shortcuts preserve radios, objective, diversity and appearance.
The **Fast** shortcut sets search detail; the separate **Fast** run button
selects the approximate calculation.
**Reset search options** restores search settings while preserving radios,
live diversity and appearance.

**Geographic coverage** rewards weighted Good/Fair/Marginal samples and penalizes
unserved samples. **Population** rewards area-weighted WorldPop density with a
geographic tie-breaker. **Target points** scores each candidate hex by direct
RF paths to specific map points or network nodes. Objective changes affect
the next scan.

### Population objective

Choosing **Population** exposes country readiness and **Load / Retry Population Data**.
Use a three-letter country code covering the receiver footprint, including the
evaluation range beyond the search boundary. Large country rasters take time
to download and decode. Missing data is not evidence of zero population;
candidates can record a geographic fallback. Check the saved availability note
and score hover. Population scores are ranking values, not distinct people
served: ray sectors overlap. See [data sources](../reference/data-sources-and-caches.md).

### Target points objective

Choosing **Target points** opens the **Target points & nodes** controls (up to 64 targets):

- **Pick on map** enters map-picking mode: click empty map space to add a target
  point, or click an existing node on the map to toggle it. Click **Done picking**
  or press `Esc` when finished.
- **Add selected nodes** adds all nodes currently selected on the map or in the
  Network panel; **Add node…** lets you toggle individual nodes or markers from
  a sorted list.
- Click any target in the list to center the map on it, click **×** to remove
  it, or click **Clear** to remove all targets.
- Radio network nodes keep their own radio profiles. Map points and Marker nodes
  use Site Finder's **Reference target radio** profile, including its transmit
  settings when the path runs toward the candidate.
- **Path direction** chooses **Downlink** (candidate to target), **Uplink**
  (target to candidate), or **Two-way**. Two-way uses the weaker margin of each
  pair for scoring and minimum-margin filtering. Hover the score to see both
  margins. Older saved scans retain their downlink interpretation.
- **Target scoring** chooses how per-target fade margins combine:
  - **Balanced (capped at Good)** *(default)* sums margin above the Marginal
    threshold up to the Good threshold, plus 1% of excess margin above Good as
    a tie-breaker so one close-in target does not overshadow weak or unreached
    targets.
  - **Minimum fade margin** scores each hex by its weakest target's fade margin
    (dB).
  - **Average fade margin** averages fade margins (dB) across all targets; pair
    it with **Require minimum fade margin** so a single close target cannot hide
    a blocked target.
  - **Sum of usable margin** sums positive fade margin above the Marginal
    threshold across all targets (unreachable targets contribute 0).
- **Require minimum fade margin** excludes candidates where any target falls
  below the threshold, keeping the heatmap and Top 10 focused on qualifying
  sites. Candidates missing required path data are omitted even with this
  option off.

If every target must meet a margin, use **Minimum fade margin** to rank the
weakest path and enable **Require minimum fade margin** with a threshold suited
to your radios and reliability needs. If few or no candidates qualify, check
the scan's availability note for missing data and exclusions. Restore the needed
terrain or clutter data, or reconsider the threshold and scan again.

Target points scans ignore **Evaluation range**, **Water coverage value**,
**Shoreline weighting**, and **Skip Existing Coverage**, and always run in **Full
quality (CPU)**. Selecting a candidate draws dashed grade-colored lines on the
map from its evaluated origin to each target.

**Skip Existing Coverage** (Geographic and Population only) excludes receiver samples already served at the
selected fade-margin level by the current, completed RF coverage calculation.
Calculate coverage for the existing nodes first. A filtered scan waits for the
current RF result and captures its usable cells and cutoff. Changing the visible
overlay does not change the scan inputs.

## Water

**Exclude fully water tiles** starts enabled for new searches. A candidate is
excluded only when its whole bounding footprint is confirmed as water by the
scan's frozen, detailed cached regional polygons, or by all-water cached land
cover when regional coverage is unknown. A valid regional tile with no water
polygons keeps the candidate eligible. Mixed shoreline/island footprints remain
eligible. If available fallback data cannot confirm the whole footprint, unknown
pixels, missing data and incomplete source coverage also keep it eligible.
Bundled Natural Earth outlines do not exclude candidates, and elevation alone
never proves an eligible footprint is water. Uncheck the option for intentional
offshore installations.

An online scan can request regional water asynchronously, but it captures the
geometry available for that scan and does not wait for missing water. To prepare
water detail, inspect the area while online and verify the intended viewport
before switching offline. Newly arriving polygons affect a new scan, preserving
the inputs of retained results.

Placement eligibility is independent of **Water coverage value**, under **Advanced
scan options**. Covered water normally receives 10% positive score weight;
unserved samples keep their penalty. **Shoreline weighting** restores more
nearshore value, decaying toward the floor over **Shore falloff distance**,
normally 3 km:

`water weight = floor + (1 − floor) × exp(−distance to sampled land / falloff)`

Scoring uses land-cover classification with an elevation fallback when it is
unavailable. Review water-heavy rankings against their available source data.

## Radios and advanced options

New Site Finder settings use **Basic - Single-Story** as TX and **Pocket Node**
as RX. Pocket Node is an application-wide built-in system: **0 dBi, 1 m AGL,
22 dBm conducted TX**, 0 dB loss, −100 dBm sensitivity and derived noise figure.
It is available in old networks and normal system pickers. All newly created
systems start at **62.5 kHz** bandwidth; explicit saved values and historical
missing-field interpretations remain unchanged. See [nodes and systems](../reference/nodes-and-systems.md).

Target transmit power affects Uplink and Two-way scans. Ordinary Coverage has a
separate **Test Node**.

**Change radios, range or model** contains system copies, height/reference,
power, gain, loss, sensitivity, noise figure, bandwidth, azimuth, front-to-back
ratio, elevation and antenna response. System selection copies resolved inputs
without changing the network profile. **Legacy radios** restores historical
10 m TX / 2 m RX, 33 dBm EIRP and 125 kHz receive inputs. Evaluation range is
shared with Coverage; frequency and model buttons open application settings.

**Advanced scan options** contains refinement, clutter, environmental noise,
placement sampling and water options. Placement supports center, average terrain,
highest point and canopy top. Average/canopy origins are model inputs, not surveyed
tower locations. Environmental noise uses a candidate-local proxy; requested
atmospheric noise is evaluated at receiving samples on CPU. These are estimates.

Keep radios, range, model, thresholds and objective consistent across comparisons.
Retained candidates keep their original inputs; **Saved scan inputs** and the
pending-settings notice expose the difference from next-scan controls. New scans
record the active sources actually captured. If a requested WorldCover import is
unavailable, the saved availability note identifies that limitation.

## Live diversity and score math

**Neighborhood** compares raw scores within a hex-step radius in each resolution
tier. Zero disables suppression. **Jealousy** controls the strength of a better
neighbor's reduction. Both update retained rankings/map on workers without RF
rescanning; changes during a scan apply at completion. **Gentler / Stronger**
adjust jealousy by 0.1. **Restore scan values** restores its original settings.
**Appearance** changes opacity/blending without changing scores.

Hover **Adjusted / Raw** for recorded contributions, sample counts, water weights,
radio margin/thresholds, actual scoring-floor range and the strongest suppressing
neighbor (or, for **Target points**, the per-target distance, fade margin, grade,
and score contribution table):

```
G = Σ good weights + 0.5 × Σ fair weights + 0.1 × Σ marginal weights − 0.1 × unserved
P = good population + 0.5 × fair population + 0.1 × marginal population
Raw = G                          (geographic objective or unavailable population)
Raw = P + 0.001 × G               (available population objective)

gap = (better raw − candidate raw) / better raw
contrast = gap + jealousy × (1 − gap)
t = 1 − hex distance / (neighborhood radius + 1)
falloff = t² × (3 − 2t)
Adjusted = raw × (1 − strongest falloff × contrast)
```

Diversity applies to positive raw scores and uses the strongest single reduction.
Unavailable receiver samples contribute zero. Weighted totals explain the actual
score; grade counts alone cannot recover it. Legacy imports without these records
state that their calculation breakdown is unavailable.

Selection follows the same candidate through ranking changes. Pin sites and use
**Shortlist** to inspect them. **Raw score** reveals the unsuppressed column.
**Fit results** fits the saved area; legacy bounds are calculated on a worker.
The selected candidate's **Score details (full calculation)** keeps the same
explanation open in the scrollable pane when a hover is too tall for the screen.

## Refine and validate

**Refine using saved inputs** scans seven half-radius children with the saved
radio/model/objective, configured sources and coverage filter. It retains earlier
tiers and the original frozen water geometry. Restore original sources or start
a new scan if those sources changed or the required water snapshot is unavailable.
Automatic refinement uses the ten best adjusted candidates of the completed tier,
deduplicating overlapping children.

Legacy imports without original inputs cannot be refined comparably. JSON saves
a coverage-filter fingerprint, not the full original Coverage array; filtered
imports need a fresh scan before refinement. A JSON file recording a water
identity also needs a fresh scan to refine, because the original water geometry
is kept only in the session that calculated it. You can still inspect and export
imported results.

The inspector (**Controls** or **Selected site**) offers **Copy evaluated coordinates** (or **Copy hex center coordinates** on legacy results without an evaluated origin) and **Create node at evaluated origin…**, which opens a **Confirm frozen radio and create node** step to add an undoable node using the scan's frozen transmitter. Legacy candidates expose their hex center
when the evaluated origin is unknown. Confirm surveyed elevation, mounting,
access and permission, then calculate ordinary CPU Coverage and links.

## Run, benchmark and save

**Full quality (CPU)** evaluates every candidate with the selected propagation
model and captured settings, including full Longley–Rice ITM. It keeps the
existing CPU model's accuracy regardless of GPU availability.

**Fast (CPU + GPUs)** evaluates every candidate using the same free-space,
diffraction and two-ray approximation on CPU workers and available GPUs. It can
run on CPU alone; if a GPU fails, the matching Fast CPU calculation handles its
work. Fast rankings can differ from full-quality rankings. Unsupported model,
radio, Target points objective, or atmospheric-noise inputs disable Fast with an
explanation; Full quality remains available.

Saved inputs identify the scan mode, and refinement keeps that mode. Validate
promising sites with full-quality scans, ordinary Coverage and links. Existing
CPU/GPU calibration measures different workloads; Fast does not present those
measurements as a calibrated mixed-device estimate.

**Benchmark this computer…** opens application-wide **Performance & Calibration**,
also available in Settings and Coverage. Persistent measurements serve both
tools. Read [benchmark this computer](benchmark-this-computer.md) for how to run
the benchmark and interpret its estimates. Terrain readiness is separate from
compute time: downloads and cold caches can add time. Scans reuse managed decoded
terrain, land-cover and population caches when their source inputs match.

Live progress uses the latest available preview, so stale intermediate views do
not accumulate while you interact with the map.

**Stop constrained scan** discards the active search and keeps the previous
completed results. For unrestricted searches **Stop and keep results**
retains received candidates and known scan inputs,
then applies current diversity. Closing Site Finder hides it and its Companion
Guide while a scan can continue. Benchmarking has an independent lifetime.
Command-line and MCP searches returning partial candidates mark the result as
stopped early; failures also include a reason. Partial output is not a completed
scan.

**Results…** provides JSON save/import, PNG export and clear. A fresh scan replaces
retained candidates, so save first. JSON retains base/refinement grids, raw and
adjusted scores, recorded calculations and original inputs. Older files remain
readable with unknown data identified honestly.

While results are drawn on the map, a small **Site Finder Results** capsule sits
at the top of the map, even with the Site Finder window closed. Its buttons open
the window, export JSON or a PNG image, cancel a running export, and clear the
results. It disappears when no results are drawn, and steps aside while Tile
Manager, Packet Delivery or target picking show their own banner.

Below the ranked candidates in the results panel, choose **Full results**,
**Top 10**, or **Selected site**,
then click **Export CSV…** for a spreadsheet or **Export GeoJSON…** for a GIS.
For **Selected site**, highlight the candidate in the list first. A refined
result at the same location is a separate candidate. Both formats preserve
the ranking. GeoJSON lists longitude before latitude.
PNG uses current appearance/map zoom; large images reduce zoom to fit 8192 pixels.
File dialogs and exports run on workers. Status and cancellation stay visible
below the workbench.

## Companion Guide

A **Companion Guide** is secondary, nonmodal help associated with a tool window.
It opens with Site Finder, dismisses independently and closes with its owner.
Turn off **Show guide when Site Finder opens** to opt out of automatic help;
**Guide** remains available. Dismissal lasts for that opening, while the auto-show
preference is saved. The reusable component supports the same behavior for
future tool guides.

Read [how Site Finder works (stages, filters, scoring, and algorithms)](../concepts/site-finder.md) for sampling
limits and model details.
