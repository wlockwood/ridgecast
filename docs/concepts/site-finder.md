# Finding sites: how Site Finder scores ground

*An explanation of the question Site Finder answers, the end-to-end stages and
filters of a scan, how a location gets a number, the CPU and GPU execution
algorithms, and where the score should not be trusted. Written for someone who
has never seen the code and does not need to.*

---

## 1. The opposite question

Coverage takes a site you have already chosen and asks *what can it reach*. Site
Finder inverts that: it takes an area and asks **which location in it would make
the best site**.

That inversion is expensive. Coverage evaluates one node against many points.
Site Finder evaluates *many candidate nodes* against many points each - every
eligible hexagonal cell becomes a hypothetical transmitter. Geographic and
Population scans evaluate rays around each one; Target points scans evaluate
paths to the selected points and nodes.

**Scan tile radius** is the nominal distance from a candidate
hexagon's center to one of its corners. It describes the size of the candidate
cell, not the spacing of receiver samples along each radio ray. Adjacent cell
centers are farther apart than this radius.

Use it when you know roughly where you need coverage but not where to put the
radio: which knoll, which ridge, which of the four water towers.

## 2. The scan pipeline: stages and filters

A scan compares candidate hexagons in the chosen area. It prepares the needed
data and excludes hexagons confirmed to be entirely water, unless you turn that
option off. It then chooses an antenna location within each remaining hexagon
and evaluates the coverage or targets you selected.

For Geographic and Population scans, **Skip Existing Coverage** can leave out
receiver samples your network already serves. For Target points, a candidate
is omitted if a target path lacks required data or fails an enabled minimum
fade-margin requirement. After scoring, **Cluster suppression** reduces the
rank of nearby alternatives so the shortlist shows more distinct locations.
Refinement repeats the evaluation at a smaller cell size around promising sites.
The sections below explain each choice; implementation details are at the end.

## 3. How one cell gets a score

The transmitter and reference receiver are independent, fully resolved scan
inputs. The legacy preset preserves historical results; saved systems can
replace either endpoint. Geographic antenna bearings stay fixed during the
sweep, and vertical response uses each modeled ray's geometric elevation.
Height, EIRP, receive gain/loss, operating threshold, noise figure, bandwidth,
and propagation settings are captured at scan start and reused by refinements.
New settings use **Basic - Single-Story** as the transmitter and the built-in
**Pocket Node** as the receiver (**Basic TX / Pocket RX**) at
62.5 kHz; legacy saved inputs retain their original values. Unsupported inputs
disable Fast with an explanation. **Full quality (CPU)** retains the selected
propagation model, including full ITM, for every candidate. **Fast (CPU + GPUs)**
uses a matching approximation across CPU workers and available GPUs; CPU fallback
within Fast retains that approximation. Fast does not implement full ITM and may
rank sites differently. Saved scans and refinements retain their original mode.
Missing terrain or required land-cover
samples contribute to an explicit unavailable count, not successful coverage.

For every candidate cell in a Geographic or Population scan, Site Finder:

1. Places a hypothetical transmitter somewhere in that cell (§4 decides where).
2. Casts **360 rays** outward, one per degree, out to the configured range.
3. Generates a terrain profile along each ray - **64 points**, so 63 evaluated
   sample points per ray, evenly spaced from the site out to the range limit.
   Each of those sample points is treated as a hypothetical **receiver**.
4. Computes path loss to each sample point, adds any clutter penalty, and turns
   the result into an SNR against the assumed noise floor. That floor is uniform
   for the candidate's sweep: the selected receiver threshold (−100 dBm in the
   legacy preset), optionally raised by the
   candidate site's environmental noise (§3 below). Requested atmospheric noise
   is instead evaluated at each receiving sample.
5. Grades every sample point against the fade-margin bands and accumulates.

> **SNR and fade margin are the same number.** RidgeCast uses both names - "SNR"
> for what it is, "fade margin" for what it is for - and the bands in **Settings
> → Fade Margin Settings** are thresholds on it, in dB. See **[From transmit
> power to fade margin](link-budget-and-noise.md)** for where the number comes
> from.

The accumulation is deliberately simple:

| Sample point grades as | Contributes (Land) | Contributes (Water at the default 10% floor) |
| --- | --- | --- |
| **Good** (default ≥ 20 dB) | **+1.0** | **+0.1** |
| **Fair** (default ≥ 10 dB) | **+0.5** | **+0.05** |
| **Marginal** (default ≥ 0 dB) | **+0.1** | **+0.01** |
| **None** | **−0.1** | **−0.1** |

The bands are the ones in **Settings → Fade Margin Settings**, shared with links
and coverage. With shoreline weighting enabled (the default), successful water
samples closer to shore can contribute more than the floor shown in the table.

- **Water coverage is discounted by default.** To keep large bodies of water
  (oceans, lakes) from artificially dominating terrestrial candidate rankings,
  successful water cells contribute a fraction of normal points. The default
  floor is 10% / 0.1×; shoreline weighting can increase it near land. This
  floor is adjustable via **Water coverage value** in Site Finder. Click the
  percentage to type a value such as `50%`, or drag the slider. Water is detected
  via the land-cover `Open Water` category (class 11), with a sea-level
  elevation fallback (≤ 0 m) when land cover is unavailable.
  NLCD is available for the contiguous US (2021), Alaska (2016), and Hawaii
  (2001). Registered crops and automatically downloaded ESA WorldCover 2021
  can supply classifications elsewhere or fill gaps. Without available land cover,
  the elevation fallback can misclassify dry land below sea level and miss lakes
  above sea level. Regional polygon outlines used for display and placement
  eligibility do not replace this RF scoring classification; review water-heavy
  rankings accordingly.
- **Population objective.** When **Population** is selected in Site Finder, scores use sampled
  WorldPop population values. These are ranking values, not counts of distinct
  people served. Site Finder reports raster availability and offers
  **Load / Retry Population Data** by country code. Missing data is not evidence
  of zero population; see the [loading workflow](../how-to/find-and-validate-a-site.md#population-objective).
  **View → Node Colors → Site Score (Population Weighted)** separately colors existing nodes.
- **Target points objective.** When **Target points** is selected, Site Finder
  replaces the 360-ray radial sweep with direct RF paths between each candidate
  origin and up to 64 map points or network nodes. Choose Downlink, Uplink, or
  Two-way. Two-way takes the weaker directional margin for each target.
  See [Target points scoring](#target-points-scoring) for scoring and filtering.

Fully water placement is excluded by default for new scans, independently of
water coverage value. The scan freezes available detailed regional water
geometry. Only a whole candidate footprint confirmed as water is excluded;
valid polygons showing land keep it eligible. Unknown regional coverage can
fall back to known all-water cached land cover. Mixed or incomplete footprints
remain eligible, and generalized Natural Earth display outlines never establish
placement eligibility. Missing water does not delay a scan; new geometry is used
by a new scan rather than changing retained results.

Population scoring records area-weighted density sums: `P = Good + 0.5×Fair +
0.1×Marginal`, then `Raw = P + 0.001×G`, where G is the geographic weighted score.
Unavailable population uses the geographic fallback. Score hovers show recorded
weighted contributions and diversity math; legacy results identify unavailable
breakdowns.

The candidate list and hover details show **Adjusted score** (used for ranking
after cluster suppression) alongside **Raw score** (before suppression). This
lets you distinguish a weaker signal prediction from a candidate that has been
down-ranked because a better site is nearby. Suppression leaves signal-band
counts unchanged.

Three consequences fall straight out of this arithmetic and are worth carrying
around:

- **The score is bounded.** 360 rays × 63 points = 22,680 sample points, so the
  maximum possible score is 22,680 (everything Good) and the minimum is −2,268
  (everything None). These bounds apply only with the **Geographic coverage** objective.
  Population-graded scores use sampled people-per-pixel values and cannot be
  compared numerically with ungraded scores; neither is a count of distinct
  people served.
- **Unreachable ground is penalised, not ignored.** A site with a good view in
  one direction and a mountain in the other is charged for the mountain. This is
  intentional: it prefers sites with all-round reach over sites with one
  spectacular corridor.
- **A "fair" point is worth half a "good" point, and ten "marginal" points are
  worth one "good" one.** The weights are a stated editorial choice about what
  makes a site valuable, not a physical quantity.

The result is also reported as four raw counts - Good / Fair / Marginal / None
sample points - alongside the composite. Those counts are what to read when you
want to know *why* one site beat another.

### Target points scoring

Instead of scanning a uniform 360-ray star around every candidate, **Target points**
asks: *"Which location in this area best serves these specific points or nodes?"*

- **Direct point-to-point evaluation (Full quality CPU)**: For each candidate
  origin, RidgeCast builds one terrain (and optional land-cover clutter) profile
  directly to each selected target at roughly 30 m sample spacing (10–600 points,
  mirroring link evaluation) and runs the selected CPU propagation model.
  **Fast (CPU + GPUs)** is disabled in Target points mode because the GPU shader
  only models uniform 360-ray stars.
- **Radio profiles per target**: Radio network nodes use their own resolved
  radios. Map points and Marker nodes use Site Finder's **Reference target
  radio** profile. The candidate radio transmits in downlink and receives in
  uplink. Two-way evaluates both directions.
- **Scope and exclusions**: Because targets are evaluated directly by coordinate,
  **Evaluation range**, **Water coverage value**, **Shoreline weighting**, and
  **Skip Existing Coverage** do not apply. **Exclude fully water tiles** still
  filters candidate placement, and **Environmental noise** (when enabled) is
  computed once at each receiver location. For uplink that is the candidate.
- **Incomplete or disqualified candidates**: If any target path lacks terrain or
  required land-cover/noise data (or any target has a non-finite noise floor),
  that candidate is omitted so partial data cannot falsely outrank complete
  coverage. When **Require minimum fade margin** is enabled, candidates where
  any target falls below the configured dB threshold are also excluded before
  color-scaling the heatmap and ranking the Top 10.
- **Exact free-space pruning and hardest-first order**: When **Require minimum
  fade margin** is active on an omnidirectional (pattern-free) link using legacy
  ITM or P.1812-inspired propagation, Site Finder first checks the optimistic
  free-space link ceiling (`tx_eirp + rx_gain - rx_loss - floor - FSPL(d)`) with
  a 1.0 dB tolerance before sampling any terrain profile. If even that
  unobstructed ceiling falls short of the required fade margin, the candidate is
  rejected immediately. Any remaining targets for that candidate are evaluated in
  ascending ceiling order (hardest target first) so doomed candidates fail as
  early as possible, while qualifying candidates restore the original target
  list order before publishing results.

Four **Target scoring** methods combine the per-target fade margins $\{m_k\}_{k=1}^N$
(in dB) against the network's Good ($T_{\text{good}}$) and Marginal ($T_{\text{marg}}$)
thresholds:

| Method | Formula | Best used when |
| --- | --- | --- |
| **Balanced (capped at Good)** *(default)* | $\sum_k \begin{cases} 0 & m_k \le T_{\text{marg}} \\ m_k - T_{\text{marg}} & T_{\text{marg}} < m_k \le T_{\text{good}} \\ (T_{\text{good}} - T_{\text{marg}}) + 0.01\,(m_k - T_{\text{good}}) & m_k > T_{\text{good}} \end{cases}$ | Balancing multiple targets so one ultra-close target (+75 dB) does not drown out a weak or unreached target while still breaking ties above Good. |
| **Minimum fade margin** | $\min_k m_k$ | Ensuring every target is covered reliably (maximizes the weakest link). |
| **Average fade margin** | $\frac{1}{N} \sum_k m_k$ | Maximizing mean headroom across targets — pair with **Require minimum fade margin** so one very strong link cannot mask a blocked target. |
| **Sum of usable margin** | $\sum_k \max(m_k - T_{\text{marg}}, 0)$ | Some targets may remain unreachable and you want maximum total usable margin above Marginal. |

### Water bodies and coastline attenuation

Sites overlooking large bodies of water (oceans, large lakes) can score deceptively
high due to unobstructed line of sight, even when no users exist out on open water.
Site Finder addresses this in two ways:

- **Water coverage value floor** (default 10%): Covered water samples receive a fractional
  weight instead of the full 1.0 land weight. At a 0% floor, deep water can contribute
  no positive score; at 100%, water is treated identically to land.
- **Shoreline weighting** (default enabled, 3.0 km falloff): Rather than a
  flat discount across all water, nearshore waters (harbors, bays, coastal waterways)
  retain near-full value, while open ocean coverage decays exponentially toward the
  floor:
  $$\text{weight}(d) = w_{\text{floor}} + (1 - w_{\text{floor}}) \cdot e^{-d / d_0}$$
  where $d$ is the distance to the nearest shoreline along the line-of-sight ray transect
  and $d_0$ is the configurable falloff distance.

Water is detected using the selected land-cover source mapped to Open Water (class 11), falling back to
sea-level elevation (≤ 0 m) when land-cover tiles are not loaded.

### Sample spacing matters more than it looks

Each ray uses a fixed 64-point profile stretched across the whole range,
regardless of what that range is. At 5 km the sample points are 79 m apart; at
20 km they are 317 m apart. The scan does not become finer when you scan closer,
and it does not become coarser in a way that is flagged when you scan further.

Likewise, rays are always 360 at 1° spacing. At 20 km, adjacent rays are 350 m
apart at the outer edge. Site Finder samples a *sparse star*, not an area. It is
a comparative instrument for ranking cells against each other, and it should not
be read as a coverage map. That is what coverage is for.

### The noise floor Site Finder assumes

Site Finder has its own transmitter and reference receiver configuration,
independent of coverage's Test Node. With the legacy preset, it uses a
**−100 dBm baseline scoring floor**. Changing the reference receiver threshold
changes that baseline. Evaluating the noise at thousands of radial sample points
individually would be prohibitively expensive.

However, candidate site locations themselves often differ wildly in ambient RF noise:
a rooftop in a noisy downtown commercial district faces a much higher noise floor
than an equivalent tower on a quiet forested ridgeline.

To account for this, Site Finder provides the **Environmental noise** toggle under **Advanced scan options**:

- **Off (default)**: every candidate is scored against the selected receiver
  threshold, −100 dBm in the legacy preset.
- **On**: each candidate cell is sampled once - available land cover over the
  configured local circle and context ring, population density (WorldPop) over the
  local circle - and the site's external man-made noise power ($F_{am}$) is computed
  from ITU-R P.372 / Hagn/NTIA. The **penalty** that noise imposes on a real
  receiver, using the selected bandwidth and noise figure, is then added to that
  baseline. Candidates in noisy or densely
  populated areas end up with a higher floor, so signals must be stronger to reach
  the Good/Fair/Marginal thresholds, and quiet terrain is favoured.

Both the sweep and per-node scores in the map's Site Score tooltips use the
same noise sampler. Their scores can differ because node-specific radio settings and
sampling geometry differ from the candidate scan. The settings
under **Ambient Noise** in the network configuration - sampling radii, land-cover
weights, the population blend and reference density - apply here too.

The optional [P.372 atmospheric component](../reference/scientific-models.md)
changes this sampling policy: noise is evaluated at each actual receiving point
on CPU, using the frozen receiver inputs and compatible measured-floor override.
Unavailable requested components produce unknown samples instead of successful
coverage; the verified atmospheric range is 20–30 MHz. Leaving it disabled retains
the candidate-origin proxy and historical defaults.

**Three mechanisms, not one.** Unintentional noise (ignition, power lines,
switching supplies) fades to near-nothing by 900 MHz. On a shared band -
902–928 MHz, 863–870 MHz, 433 MHz - two others take over: the in-band traffic of
every other radio around, and desensitization of a poorly filtered receiver by
the high-power licensed services next door. Both track development density the
same way land cover does, so one sampling pass drives all three.

**The spread stays useful across bands.** Between a dense-urban and a forested
candidate, the reference receiver's floor moves about 10.6 dB at 146 MHz and about
9.0 dB at 915 MHz - different mechanisms doing the work, comparable result.
Expect it to reorder a shortlist, not merely break ties. Turning it on makes a
scan slower and may download land-cover and population tiles.

**Ranking is sounder than the absolute number.** The in-band traffic figure is a
seed calibrated to put dense urban near -111 dBm, not a measurement. Candidates
are compared on equal terms, but do not read a candidate's floor as what a
receiver there would actually measure without checking it against one.

See **[From transmit power to fade margin](link-budget-and-noise.md)** for how the
environmental noise model works in detail, and why the reference receiver's noise
figure is what decides whether any of this is visible.

## 4. Where in the cell the antenna stands

A hexagonal cell 100 m across is not a point, and the highest ground in it can be
several meters above the lowest. **Site sampling strategy** decides which point
inside the cell the hypothetical antenna stands on:

| Strategy | Sampled base for the antenna height |
| --- | --- |
| **Height at Hex Center** (default) | a single elevation sample at the cell center |
| **Average Height in Hex** | the cell's mean ground height, antenna at the center |
| **Highest Point in Hex** | the highest ground point found in the cell |
| **Highest Point on Land Cover** | the top of the tallest ground-plus-clutter in the cell |

The last two model *"put the tower on the best spot in this cell"* rather than on
an arbitrary point in it, which is usually the honest question - you are not
going to build on the exact centroid.

The non-center strategies sample a 5×5 grid across the cell, keeping only the
points that actually fall inside the hexagon, and pick from those. So they cost
extra elevation lookups per cell, and they are less exact than the phrase
"highest point" suggests: the true summit can sit between grid samples.

The scan adds its selected transmitter height `h` above the sampled base.
The legacy preset uses `h = 10 m`:

| Strategy | Antenna elevation used by the scan |
| --- | --- |
| Height at Hex Center | Center ground elevation + h |
| Average Height in Hex | Mean sampled ground elevation + h |
| Highest Point in Hex | Highest sampled ground elevation + h |
| Highest Point on Land Cover | Highest sampled ground-plus-clutter elevation + h |

For example, with a 10 m transmitter height, 100 m ground plus 20 m canopy puts
the land-cover strategy's antenna at 130 m above sea level, not at the 120 m
canopy top. It answers
"how good could this cell be with a mast above that surface"; use it only when
that mounting height is plausible.

## 5. Filtering out what you already have

**Existing-coverage filtering** takes the coverage your network already provides
and **skips every sample point already served** at or above a cutoff SNR. Skipped
points contribute nothing at all - not the positive of being covered, not the
negative of being missed.

The scan therefore ranks candidate sites by **what they would add**, not by their
raw reach. A site in the middle of your existing footprint scores near zero
however commanding its view is, which is exactly the ranking you want when
choosing where to expand.

Turn it on with **Skip Existing Coverage** in the Site Finder window. The
**Already Served At** choice sets the cutoff to one of your network's coverage
color thresholds:

- **Marginal or better** skips any usable coverage, so only true gaps score.
- **Fair or better** (the default) still rewards sites that would strengthen
  weak Marginal fringes.
- **Good only** also rewards sites that would strengthen Fair areas.

Because the cutoff follows the network's thresholds, "served" means the same
thing it means on the coverage map.

The comparison is made against the coverage currently on the map, binned onto
the global hex grid at the coverage resolution while keeping the strongest SNR
in each cell (`ExistingCoverageFilter`). Before scoring each sample point along
a ray, Site Finder checks that grid; served samples skip path-loss evaluation
and tallying altogether. It covers whichever nodes that coverage run included,
so calculate coverage for the whole network first if you want to rank against all
of it. With no coverage calculated, nothing is skipped. A scan waits for an
active coverage calculation to finish before starting. The setting
applies to the next scan; it does not rescore existing results. The FCC license
overlay's **Site Finder score** coloring honors it too. Scores shown for your
existing nodes ignore it, because each node's own coverage would otherwise hide
it.

## 6. Refining without paying for it everywhere

Fine resolution over a whole map is quadratically expensive: halving the cell
size quadruples the cell count. **Recursive refinement** avoids paying it
everywhere.

After a pass, the **top ten cells by post-suppression score** are subdivided and
rescanned at **half** the resolution. Ten, not a percentile and not a threshold -
and *post*-suppression deliberately, so the seeds are ten distinct local peaks
rather than ten near-identical neighbours from the same plateau (§7).

The subdivision is a seven-cell cluster: one child centered on the parent plus its
six immediate neighbours. Together they cover the parent hexagon and extend
slightly beyond its boundary.
Adjacent parents overlap at their shared boundary children, which are
deduplicated by grid coordinate. So each recursion level adds at most 70 cells,
usually fewer - a bounded, cheap step regardless of how large the original scan
was.

A coarse pass therefore finds the *region* and a fine pass finds the *knoll*
inside it, without a fine pass over the valley floor. Recursion is capped at 5
levels, and the child resolution derives from the finished scan rather than from
the Scan tile radius, which recursion never modifies.

## 7. Cluster suppression, and "jealousy"

One good ridge does not produce one good cell. It produces a blob of dozens of
high-scoring cells that all see the same thing, and a top-ten list made of ten
points along one ridge tells you nothing you did not already know.

**Cluster suppression** fixes that. Every site keeps its raw score unless a
higher-scoring site sits within the **cluster radius** - counted in hex steps at
that scan's own resolution, default 3. (Because recursion halves the resolution,
"3 cells" is a different physical distance at each tier, which is why tiers are
suppressed independently: hex adjacency only means something within one
resolution.)

The whole rule, for one cell with raw score `s`:

```
for each better-scoring neighbour at distance d within the radius n:
    t        = 1 − d / (n + 1)
    falloff  = t² · (3 − 2t)                    # smoothstep: 1 nearby → 0 at the edge
    gap      = (s_neighbour − s) / s_neighbour  # 0 for a tie, → 1 for a much better site
    contrast = gap + jealousy · (1 − gap)       # jealousy blends gap-proportional → 1

suppression = the largest falloff · contrast over all such neighbours
final score = s · (1 − suppression)
```

Three things fall out of that, and they are what you actually need:

**Distance** eases the effect smoothly, from full strength at an adjacent cell to
zero just past the radius. The smoothness matters - a hard cutoff would draw
visible rings. Only the *strongest single* suppressor applies, which keeps the
result continuous where two peaks' neighbourhoods meet.

**Jealousy** (0 to 1, default 0.75) sets *what it takes* to suppress a neighbour,
interpolating linearly between the two ends:

- **At 0**, `contrast = gap`: suppression is proportional to the relative score
  gap. Real scans often score neighbouring cells within a fraction of a percent
  of each other, so this end barely changes the picture at all.
- **At 1**, `contrast = 1` regardless of gap: winner-take-all. *Any* better site
  within the radius suppresses this one by the full distance falloff, however
  small the gap. Only each neighbourhood's single best cell keeps its score, so
  true peaks pop out of an otherwise uniform "goodish" plateau.
- **At 0.75**, the default, a cell with a negligible gap is still suppressed to
  about three-quarters of the winner-take-all amount - closer to the aggressive
  end than the number suggests.

**Exact ties survive together** at any jealousy: neither is strictly better than
the other, so neither suppresses. Cells scoring zero or less are left alone.

Suppression is applied to a **stored raw score**, and recomputed from it. Moving
the radius or jealousy sliders automatically re-clusters the existing results
in a background worker without rescanning. Both the heatmap and Top 10 rankings
update from the latest slider values; changes during a scan or export wait until
it finishes. **Restore scan values** restores the completed scan's captured
values. Recursion tiers are suppressed independently of one another, because hex
adjacency only means something within a single resolution.

> **What jealousy is not.** It does not change which sites are good. It changes
> how aggressively near-equals are hidden so the good ones are visible. If you
> raise it and a site disappears, that site had a better neighbour.

## 8. Execution algorithms: Full quality (CPU) vs Fast (CPU + GPUs)

RidgeCast has an application-wide **propagation model** setting: **ITM**
(Longley–Rice, the default), **terrain diffraction (P.1812-inspired)**, or the
configured **P.1812-7 outdoor** model. That setting determines the physics used
to turn terrain into a path-loss number. Separately, Site Finder offers **Full
quality (CPU)** and **Fast (CPU + GPUs)**:

- **Full quality (CPU)** evaluates candidates with the selected propagation
  model and captured settings. Target points always uses Full quality.
- **Fast (CPU + GPUs)** uses an approximation based on free-space loss,
  diffraction and a two-ray floor. CPU workers and available GPUs share the
  work; it also runs on CPU alone. If a GPU fails, the matching Fast CPU
  calculation handles its work. Fast requires compatible radio, model and
  noise settings; otherwise Full quality remains available.

Details of all three models are in **[Choosing a propagation
model](propagation-models.md)**.

Use Fast to explore an area, then validate promising candidates with Full quality
and ordinary CPU Coverage and links. Fast is an approximation, and it can miss
sites that full ITM would rank highly. An exhaustive Full quality scan remains
available when that matters.

## 9. Making a scan finish

Cost is driven almost entirely by **how many cells there are**, which grows
linearly with the area scanned and quadratically as the resolution becomes finer -
halving the cell size quadruples the count.

Range behaves differently, and counter-intuitively. Because each ray always uses
the same 64-point profile however far it reaches (§3), **doubling the range does
not double the work per cell**. What it does do is spread the same 22,680 samples
over four times the ground, and require terrain data over four times the area -
so a longer range costs mostly in *downloads* on a cold cache, and in accuracy,
rather than in computation.

Site Finder ships three intent presets:

| Preset | Resolution | Recursion | Notes |
| --- | --- | --- | --- |
| **Fast** | 200 m | 0 | A first look at a wide area |
| **Balanced** | 100 m | 1 | With land-cover clutter |
| **Detailed** | 30 m | 2 | With land-cover clutter |

The window also shows candidate-count, terrain-readiness and a compatible
Full quality CPU runtime estimate. Fast is identified as not calibrated.
The [application-wide benchmark](../how-to/benchmark-this-computer.md) measures
real CPU Coverage and CPU/GPU Site Finder work, sharing persistent calibration
between both tools. Downloads are separate from measured computation time.

Stopping an in-progress scan **keeps everything computed so far**: partial results
are clustered and retained rather than discarded, so a scan that is taking too
long can be stopped and read rather than abandoned.

Scans run outside the UI thread and publish immutable result views assembled on
workers. The desktop consumes the latest bounded preview instead of accumulating
stale updates, keeping progress and map interaction independent of the full
retained result set. Matching scans reuse decoded source caches; acquisition and
missing inputs still add work.

## 10. Reading and sharing the results

- **Live vector overlays with multi-tier hex knockout** draw scored cells on
  the map as they arrive. On recursive scans, RidgeCast subtracts finer child
  hexes in screen space from overlapping coarser parent fills and outlines so
  translucent tiers never double-blend.
- **Top-site ranking** with click-to-center.
- **Fortuity** is a "punches above its height" figure: the site's score divided
  by the square of the cell's average ground elevation in meters, where that
  average is the mean of the cell's center and its six corners, floored at 1 m so
  a sea-level cell cannot divide by zero. Dividing by height *squared* penalises
  tall ground hard, which is the point - it surfaces modest hills that a raw
  ranking, which naturally favours mountains, would bury. It is shown on hover
  alongside the raw score and the average elevation it was computed from.
- **Population grading** (optional) uses area-weighted density sums under Good
  samples fully, Fair at half and Marginal at a tenth, plus 0.001 times the
  geographic score as a tie-breaker. Unserved samples contribute through that
  geographic tie-breaker. These are comparative ranking values, not distinct
  people served; sampled ray sectors overlap.
- **JSON import/export** retains original radio, model, sampling, and suppression
  assumptions. **CSV and GeoJSON** export ranked full, top-ten, or selected
  candidates, including raw scores, per-cell resolutions, and recorded origins.
  Refinement requires the original source inputs, coverage filter and frozen
  water geometry. JSON records water identity without embedding polygons; an
  unavailable original snapshot requires a new scan before refinement.
  Old imported files retain explicit unknown assumptions and origins. **PNG
  rendering** provides a visual summary for review and sharing.

## 11. What a site score is not

- **It is not a coverage map.** It is a sparse star of 360 rays sampled at 63
  points each. Use it to rank cells; use coverage to see what one of them
  actually reaches.
- **It is comparative, not absolute.** A score of 8,000 means something relative
  to the other cells in the same scan and very little on its own.
- **It ignores ambient noise unless you ask it not to** (§3). With **Environmental
  noise** (under **Advanced scan options**) off, urban and rural candidates of identical geometry score
  identically; with it on, the candidate-local penalty can materially reorder
  shared-band UHF results. Unintentional man-made noise alone is smaller there;
  shared-band traffic and receiver desense add separate terms (§3).
- **It does not know whether you can build there.** Land ownership, access,
  power, backhaul, zoning, and whether the "highest point in hex" is somebody's
  roof are all outside the model. Site Finder produces a shortlist for a human to
  investigate.
- **Check final links with the installed radio assumptions.** Geographic and
  Population scans evaluate an area. Target Points evaluates direct paths with
  the chosen path direction. Model a finalist as a network node and calculate
  links using the actual radios; see [Network analysis](network-analysis.md).
- **The weights are an editorial choice** (§3), as is fortuity's division by the
  square of elevation. They are defensible, not derived.

---

## Scoring and algorithm details for maintainers

These are the exact rules and implementation mechanisms behind the pipeline
above. Primary sources: `crates/ridgecast-engine/src/engine/site_finder/mod.rs`,
`crates/ridgecast-engine/src/engine/site_assumptions.rs`, `crates/ridgecast-engine/src/engine/site_fast.rs`, and
`src/app/ui/hex_knockout.rs`.

**Lock-free terrain and land-cover preparation.**
`prepare_terrain_for_candidates` computes the tight axis-aligned bounding box
around candidate coordinates and any target coordinates (padded by range/margin
plus 500 m) and calls `TerrainManager::prepare_bounds`, which pins blocks via
`TerrainFootprint::Bounds` within the 64 MiB `DEFAULT_PREPARED_BYTES` limit.
Evaluation prefers scan-wide `PreparedTerrain`, falling back to batch-level or
per-candidate `PreparedTerrain`, and finally to a per-thread
`CachedWorkerTerrainSampler` without taking global terrain config locks per
sample. When clutter or `HexHighestLandCover` origin sampling is active,
`LandCoverManager::prepare_site_scan_snapshot` warms cached NLCD tiles and
automatic crops into an immutable `LoadedLandCoverSnapshot` when the covered
extent spans at most 100 1°×1° cells.

**Shoreline distance algorithm.** `compute_ray_coastline_distances` builds a
64-bit water bitmask over the ray's `PROFILE_POINTS` (64) samples using land
cover Open Water (class 11) with a ≤ 0 m elevation fallback when class 0 is
returned. All-land rays receive distance 0; all-water rays receive `f64::MAX`.
Mixed rays run one forward pass (distance from previous land sample) and one
backward pass (minimum with distance to next land sample) in $O(64)$ time.

**Target points exact pruning and pattern fast paths.**
`evaluate_target_points_scan` first resolves per-target noise floors once and
exits early with all candidates `Unavailable` if any target noise floor is
non-finite. When `min_fade_margin_db` is set and a target uses an FSPL-compatible
propagation model (`supports_optimistic_fspl_gate()`: `ItmLongleyRice` with legacy
settings or `ItuRP1812`) with no vertical or measured pattern, candidates whose
free-space link ceiling falls below `min_req - FREE_SPACE_GATE_MARGIN_DB`
(`1.0 dB` slack) fail immediately as `BelowMinMargin` before profile sampling.
Surviving targets per candidate are sorted in ascending ceiling order (tie-broken
by original index) so the hardest target runs first; output `target_records`
are restored to `[0..targets.len()]`. Omnidirectional links (`!has_directional_pattern()`)
skip `ray_elevation_deg` and `bearing_deg` in Fast, Full CPU, and Target Points.

**Fast vs Full CPU scheduling.** `GpuEngine::cached_hardware_adapters` caches
initialized physical GPUs per process (invalidated if a Fast scan encounters a
device failure). Fast selects batch sizes `(1, 8)` when `total_points < 64`,
`(8, 32)` at `>= 64` candidates with GPUs, and `(16.min(total_points), 32)` on
CPU alone; when GPUs are present and `total_points >= gpu_batch * 2`, each GPU
lane runs a 1-deep `sync_channel(1)` prefetch producer (`prepare_fast_batch`)
ahead of dispatch (`finish_fast_batch`). GPU samples whose SNR lands within
0.02 dB of any threshold recompute loss with `stabilize_grade_loss` on the
canonical `f32` CPU path (`site_fast::calculate_radial`). Completed Fast results
are re-sorted to input lattice order before cluster suppression. Full CPU
processes 16-candidate chunks, parallelizing across candidates and `(0..NUM_RAYS)`
via Rayon.

**Multi-tier hex knockout.** Screen rendering in `src/app/ui/hex_knockout.rs`
runs Sutherland–Hodgman half-plane clipping (`knock_out_fill`,
`knock_out_segment`) to subtract finer tier hexagons from coarser parent fills
and border segments, with `EDGE_EPSILON_PX = 1e-3`, `MIN_PIECE_AREA_PX2 = 0.02`,
`MIN_SEGMENT_LENGTH_PX = 0.05`, and `MAX_PIECES_PER_HEX = 128` per cell.

**Grade weights.** Each of the 22,680 sample points is graded once against the
captured Good / Fair / Marginal SNR thresholds and adds `+1`, `+0.5`, `+0.1`
(each times the sample's water weight) or, for None, a flat `−0.1`. The None
penalty is *not* scaled by the water weight, so open water that cannot be
reached still costs a full `0.1`. `SITE_SCORE_MAX` is 22,680 and
`SITE_SCORE_MIN` is −2,268.

**Population blend and tie-break.** With the **Population** objective selected and a
population raster loaded, each graded sample also records its location and its
annular area (radius × radial step × one degree). The three grade groups are
summed with area weighting, and the stored score is

```
score = (Good + 0.5·Fair + 0.1·Marginal)  +  0.001 × geographic score
```

where the three populations are the area-weighted sums per grade. The geographic
score is therefore only a tie-breaker: it moves a population-graded score by
at most about 22 points, and it matters only between candidates whose weighted
population is otherwise nearly equal. If no population raster is loaded the
geographic score is used unchanged.

**Target points math.** With **Target points** enabled, each candidate is evaluated
against all $N \in [1, 64]$ frozen `ResolvedSiteTarget` endpoints using full CPU
point-to-point path loss and per-target noise floors. Candidates with any
unavailable path or any target margin below `min_fade_margin_db` (when set) are
dropped before cluster suppression. Cluster suppression still operates on the
resulting positive `base_score` values within each resolution tier; negative
scores (possible in **Minimum** or **Average** mode when margins are negative)
are left unsuppressed.

**Global hex grid.** Candidate cells are cells of one pointy-top axial `(q, r)`
lattice anchored at latitude 0, longitude 0, with cell radius equal to the scan
resolution. The projection is a plain affine map with fixed scales
(111,320 m per degree of latitude; 111,320 × cos 45° m per degree of
longitude), *not* `cos(latitude)`. A latitude-dependent scale would shear the
lattice by many cells a few hundred kilometres from the origin and make cells
jitter. The consequence is that a cell's east–west ground width is
`cos(latitude) / cos(45°)` of its nominal width: roughly nominal in the
mid-latitudes, 1.41× at the equator and 0.71× at 60°. Cell outlines must come
from the lattice (`hex_cell_polygon`), not from a hexagon sized in meters.
Every scan, refinement, coverage filter, and cluster-suppression lookup uses
the same lattice, so they agree on which cell a point belongs to.
`scan_points_for_bounds` returns the cell centers inside a bounding box in
ascending `q`, then `r`, order.

**Refinement children.** A refined cell is replaced by seven children at half
the parent's radius (`SUBDIVISION_RESOLUTION_RATIO = 0.5`): one on the parent's
center and its six neighbours on the child lattice. Neighbouring parents share
boundary children, which are de-duplicated by child-lattice coordinate.

**Diversity (cluster-suppression) rules.** Suppression is recomputed from the
stored `base_score`. Per resolution tier it builds a dense grid over the tier's
bounding box (or a hash map when the box would exceed 8,000,000 cells), then
walks rings outward from each cell. For ring distance `d` the falloff is the
smoothstep of `t = 1 − d/(radius+1)`; the walk stops as soon as the next ring's
falloff cannot beat the suppression already found. Cells with a score of zero
or less, and a radius of 0, are left unchanged. The strongest single suppressor
is kept and recorded (neighbour hex, distance, falloff, contrast) so score
hovers can show the arithmetic.

**Ranking list.** The Top 10 list keeps the ten highest finite
*post-suppression* scores (the helper caps any request at 100). Candidates with
equal scores keep their input order, so the earlier result stays ahead.

**The Fast model identity.** A scan's frozen assumptions store its model as a
string: `cpu` (Full quality) or `fast_cpu_gpu_v1` (Fast). Older saved scans that
say `gpu` load as Fast. Any other value is rejected on load. The `_v1` suffix is
part of the saved format: changing the Fast arithmetic requires a new identity,
so a retained scan is never silently re-interpreted. Fast evaluates all 360
rays with the free-space, three-edge Deygout and two-ray model described in
[Choosing a propagation model](propagation-models.md#5-the-fast-approximation).
CPU workers and each GPU claim unique candidate ranges from a shared counter,
so a slow device only delays its own batch. A batch whose device fails is retried
once with the identical CPU approximation, and results from a superseded scan
generation are discarded. Where an SNR lands within 0.02 dB of a grade threshold,
the canonical f32 CPU loss is used instead of the GPU value, so device rounding
cannot change a grade.

---

## Where else to look

- **[Coverage maps](coverage.md)** - confirming a shortlisted site properly.
- **[From transmit power to fade margin](link-budget-and-noise.md)** - the bands
  Site Finder grades against, and the environmental noise model it can include.
- **[Choosing a propagation model](propagation-models.md)** - including the GPU
  approximation the fast path uses.
- **[Clutter, LiDAR, and canopy density](clutter-and-lidar.md)** - what the
  land-cover clutter option is charging for.
- **[Network analysis](network-analysis.md)** - ranking candidate sites that are
  already modeled as nodes.
