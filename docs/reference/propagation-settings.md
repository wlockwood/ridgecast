# Propagation settings

Enter the project's operating frequency in MHz under **Settings → Network
Frequency…**, for example `910.525`. The dialog shows the selected propagation
model's frequency range. Model limits can differ from the network editor's
entry limits. The P.1812-inspired terrain diffraction model reports the
effective frequency if it uses a model endpoint.

Both interface modes offer **Settings → Application Preferences**, **Network
Frequency…**, and **Fade Margin Settings**. In **Advanced**, choose the
application-wide propagation model under **Settings → Application Preferences →
Propagation**.
The selection applies consistently to calculated network links, coverage, Site
Finder, previews, amateur links, and diagnostics. Changing it invalidates
affected results; persistent coverage cache entries remain separated by model.

## Propagation models

| Model | Behavior |
| --- | --- |
| **ITM / Longley–Rice** | Default terrain-aware model using the bundled C++ implementation. Supports the optional measured-surface scopes and GPU-assisted interactive approximation. |
| **Terrain diffraction (P.1812-inspired)** | Native free-space plus dominant-edge terrain approximation. It does not implement complete P.1812 or clutter loss and runs on the CPU profile path. |
| **P.1812-7 outdoor (ITU troposcatter correction)** | Separate complete outdoor CPU method with explicit environment and genuine time/location percentages. See [scientific contract and validation](scientific-models.md#complete-outdoor-p1812). |

The inspired model's stored P.1812 time percentage remains normalized to 50%.
The complete model has independent genuine time/location settings. Expand
**Complete P.1812 outdoor assumptions** to enter `DN`, `N0`, uniform radio-climatic zone,
time/location percentages, polarization, prediction resolution and optional
coast distances. Prediction resolution and coast distances follow your chosen
[display units](display-units.md); coast distances are still stored in
kilometers. Its selector becomes available once the required inputs validate.
While you edit an incomplete draft, a selected Complete P.1812 model continues
to use its last valid assumptions. Use **Restore applied assumptions** to
resume editing those values. If RidgeCast opens a saved configuration with
incomplete inputs for that model, it uses ITM and keeps the draft for repair in
Application Preferences.
Missing terrain or required clutter makes a prediction unavailable. MCP
`change_settings` accepts `propagation_model: "itu_r_p1812_7_outdoor"` and a complete
`p1812_complete` object; `describe_settings` reports the revision and inputs.

## Advanced ITM inputs

**Advanced ITM environment and statistics** sets relative permittivity (>1),
conductivity (positive S/m), sea-level surface refractivity (250–400 N-units),
one of seven climates, vertical/horizontal polarization, and independent
statistical confidence/reliability (1–99%). **Restore legacy ITM preset** sets
15, 0.005, 301, continental temperate, vertical, and 50/50 exactly. Older files
use this preset. RF jobs snapshot the inputs; coverage identity includes them.
Nonlegacy inputs use CPU and bypass free-space reachability pruning checked only against the old
preset. See [statistical conventions](../concepts/propagation-models.md).
MCP **change_settings** accepts an optional complete `itm` object; settings
reports expose exact inputs and requested percentages.

## Optional ITM measured surfaces

In **Advanced**, open **Settings → Terrain & Geodata Settings** and find
**LiDAR surface clutter** for the LiDAR scopes,
source, ground policy, grid spacing, node-area context, corridor width, and
surface-cache status. These controls apply to ITM / Longley-Rice; select the
propagation model and its environment inputs in **Application Preferences**.
Moving the controls does not change saved settings or existing cache identities.

**Source selection → Automatic — regional first** tries applicable regional
providers before national providers, filling missing coverage and recovering
from provider failures while retaining usable regional samples. New settings
use Automatic; older saved source choices remain unchanged until you opt in.
Automatic mode hides the provider browser. In **Use one source only** mode,
expand **Browse other sources** to see the regional and national lists.
The browser lists providers with surface-clutter products and their availability.
The configured elevation source supplies the propagation profile; some sources
can include trees or buildings. Paired ground metadata is retained only where
needed to derive clutter height.
**Browse region** filters the regional list. In Automatic mode, calculation
geometry chooses providers, including all applicable regions across a border.
State entries can describe individual surveys or partial coverage. Each source shows its
access, licensing, ground-pairing and integration requirements. Selecting a
provider row for inspection does not change calculation inputs; **Use only this
source** selects a manual override and disables provider fallback. Return to
Automatic to restore fallback. Unavailable entries state the access or
data requirement that remains. Prepared local surface/ground pairs can also be
imported through the local-data window.

Each provider's **Advanced delivery settings** distributes independent objects among healthy enabled
endpoints for the selected dataset. Native EPT tiles prefer the least-busy backend
and rotate equally busy backends. Other asset readers use stable object affinity,
so callers sharing an object still share its transfer. It does not select a
different survey or provider. Byte-range readers retain their successful mirror
and source validator. A transient failure falls back to another enabled
endpoint; provider cooldowns and per-backend limits still apply.

General templates use `{url}` or full object `{path}`. Legacy USGS templates
use `{dataset}` and `{path}`; NOAA templates use `{path}` relative to its bucket.
Mirrors must expose identical objects. Changing a hostname preserves tile cache
identity, and each acquisition keeps its captured endpoint list. AWS bucket
aliases share capacity; the default USGS aliases alone do not provide independent
bandwidth. Parallel speed gains require independent equivalent mirrors.

The Downloads window keeps activity, timing and byte statistics in fixed columns
as text changes. LiDAR batches summarize concurrent receiving, connecting or
waiting requests, with receiving taking priority and a minimum 750 ms between
changed summaries. Long text is truncated with its full value available on hover.
A reserved idle line reports when no bytes have arrived for at least five seconds.

See the [catalog format and extension guide](lidar-source-catalog.md) for the
editable JSON sidecar, schema, state references and reload behavior.

Both scopes are disabled by default.

| Setting | Default | Valid range | Effect |
| --- | ---: | ---: | --- |
| LiDAR inside each node’s land-cover blob | Off | On/off | Replaces categorical height in the connected patch of matching land cover around each node, up to the configured limit. |
| LiDAR along eligible links | Off | On/off | Replaces categorical height in a narrow corridor after free-space and terrain-only ITM screening; see below. |
| Estimate missing clutter from global terrain models | Off | On/off | Uses a coarse GLO-30 surface minus GEDTM30 modeled ground where the actual selected terrain is GEDTM30 and LiDAR is unavailable. Enable both terrain sources. Where GLO-30 itself supplies terrain, additional clutter is suppressed to avoid counting the same surface twice. |
| LiDAR ground policy | Conservative v1 for new settings | Conservative v1 / Legacy minimum return v1 | Requires bounded classified-ground support, or explicitly allows the earlier unclassified minimum-return estimator. |
| Source selection | Automatic for new settings | Regional-first automatic routing or one provider only | Chooses clutter acquisition and fallback; the configured terrain source remains authoritative. |
| Blob maximum range | 1,000 m | 30–1,000 m | Bounds a node's connected land-cover component. |
| Link half-width | 3 m | 1–25 m | Sets the corridor width on each side of the link centerline. |
| Surface context | 250 m | 25–500 m | Adds context around a node-blob envelope. |
| LiDAR cell size | 1 m | 0.5–5 m | Choose a preset or type the raster cell size in your display units. |

Measured data supplies obstruction height above ground. RidgeCast uses the
selected elevation source for the propagation profile instead of splicing raw
LiDAR elevations into it. Stored return-density ratios are diagnostic metadata;
categorical land cover remains the attenuation-density input.

### Set up the modeled clutter fallback

Use this option to estimate obstruction heights for an ITM / Longley-Rice link
or coverage calculation where surveyed LiDAR heights are missing.

1. Switch to **Advanced** at the right end of the menu bar. In **Custom**,
   set **Top Menu Bar** to **Advanced**. Select **ITM / Longley-Rice** under
   **Settings → Application Preferences**.
2. In **Settings → Terrain & Geodata Settings**, find **Terrain Data Sources**.
   Enable **GEDTM30 modeled ground** and **Copernicus GLO-30**. GEDTM30 estimates
   the ground height. GLO-30 estimates the height of the surface, which can
   include vegetation and buildings. RidgeCast uses GEDTM30 after higher-priority
   terrain such as a preferred local file or USGS 3DEP. The estimate applies
   only at locations where GEDTM30 actually supplies ground.
3. In the same window, find **Modeled clutter fallback** and select
   **Estimate missing clutter from global terrain models**. Leave the two LiDAR
   checkboxes off if you only want the modeled estimate. Turn them on to use
   measured heights where a survey is available.
4. For signal loss through clutter, turn on **Enable Land Cover in Propagation**
   in **Settings → Land Cover Settings**. Run the link or
   [calculate coverage](../how-to/generate-and-export-coverage.md#calculate-coverage)
   while online so RidgeCast can fetch missing files.
5. In Link Profile, look for **modeled global obstruction** in the model badge.
   **Modeled clutter inputs missing** means some locations lacked a usable pair
   of ground and surface heights. A link can show both messages.
   For coverage, open **Results → Run details** after the run. You can also
   open **File → Export → Analysis Results → Coverage Reports…**. Look for
   **Modeled global obstruction sampled in … profile evaluations** in the run
   description. These counts summarize the run. For a particular route near
   a survey boundary, run that link and check its own badge. A missing counter
   or a count of zero indicates that the coverage run did not sample the estimate.

To prepare those files before disconnecting, use
[offline task readiness](../how-to/work-offline-and-manage-caches.md#prepare-a-specific-calculation-task).

The global estimate combines independently produced approximately 30 m datasets
from different dates. Misalignment, vertical offsets and model errors can create
false or missing obstructions; it is not a survey of trees or buildings. Missing
or implausible differences retain the categorical estimate. While this option
is on, computed link and coverage results are recalculated so a temporary input
failure cannot persist as a fallback result; downloaded terrain remains cached.
Enable land cover to provide the material classes used for clutter attenuation.
Without it, modeled height can still change an antenna referenced to the surface,
but does not add interior clutter attenuation.
Link result provenance reports when the estimate was sampled or added clutter
was suppressed over a GLO-30 terrain sample. Coverage reports count profile
evaluations that sampled the estimate, lacked a usable estimate, or suppressed
extra clutter over GLO-30; these are run totals, not per-cell provenance.

Before network corridor downloads, terrain-only ITM uses the selected elevation profile, captured environment
and the final link solve's terrain spacing (about 30 m, bounded to 10–600
samples). Both directions must fail with 6 dB of safety margin to skip LiDAR.
Missing terrain and surface-relative antennas keep their requests, since a
measured mounting surface can raise the antenna elevation.

The Downloads row groups whole compressed EPT point-cloud files, including
points outside the narrow corridor that are discarded during processing. Its
byte count is data transferred so far, not the size of the finished LiDAR grid.
The batch has no known total byte count, so an ETA may be unavailable. Smaller
LiDAR cells select finer source detail and can require more files and processing.

Conservative v1 requires observed classified ground or classified inference
within a 300 m inherited source-cell bound, and observed DSM or filling within
two diagonal cells plus 0.1 m rounding tolerance. Both policies reject failed
source support and retain real classified zero. For a roof-only unclassified
20 m return, legacy estimates ground at 20 m and obstruction at 0 m; conservative
retains the configured categorical height (for example 20 m). Rejected cells
continue to older usable acquisitions before categorical fallback.

Old saved explicit `itm_dsm` objects lacking `ground_policy` deserialize as
`legacy_minimum_return_v1`, preserving their numeric behavior. An absent
`itm_dsm` object keeps LiDAR disabled. New settings and newly enabled absent
objects use `conservative_v1`. Saved policies are explicit; changing one
invalidates prediction caches while reusing the same supported surface data.
Old derived surfaces lacking support are rebuilt, with raw point clouds reused.
Headless/MCP `change_settings` accepts `lidar_ground_policy` with those same two
versioned strings; `describe_settings` reports the selected policy. Each headless
Engine supplies its own captured policy to point, profile, link and height
requests, even if process-wide compatibility defaults later change.
The map's diagnostic hillshade may still display estimates rejected for RF.
Point reports retain those estimates in `lidar_surface`; the compatibility
`measured_obstruction_height_m` field is populated only for policy-usable data.
`lidar_support` also reports evidence where missing ground or surface prevents
a numeric obstruction height.

Registered local DSM/DTM pairs remain usable under both LiDAR ground policies,
in their configured priority. Point reports retain `lidar_surface` with an
explicit `origin` (`supplied_raster` or `native_lidar`); supplied rasters have
`support: null` and `lidar_support: null`, because native return evidence is
unavailable. `measured_obstruction_height_m` remains the policy-usable numeric
field. A rejected native estimate stays visible in `lidar_surface` while that
compatibility field is empty. Engine queries and map point details use their
own full settings snapshot, including the registered pair list.

Individual link profiles and antenna-height solves explicitly prepare enabled
surfaces in the background. Their status distinguishes measured, partial, and
categorical data, cold/warm cache, and offline operation. **Cancel preparation**
stops a selected profile; **Refresh profile** captures newly available data.
See [Evaluate a radio link](../how-to/evaluate-a-radio-link.md). Each calculation
retains its geometry, source, settings, and rasters for its lifetime. Changing
the selected propagation model affects new calculations; a running network,
coverage, link, or height calculation continues with its captured model. Frozen
contexts retain at most 256 crops and obey the configured decoded-surface memory
budget; a limit is reported and omitted cells use categorical clutter.

Headless link, terrain-profile, and height-solve reports include `surface_status`
with the captured ground policy, usable/total centerline-probe counts,
observed/inferred/estimated ground counts, surface support and rejected/missing
counts, plus preparation/cache state. The older `measured_probes` field is
retained as an alias for `policy_usable_probes`; neither is a survey-confidence
score. Their cancellable worker APIs accept a caller-owned cancellation flag. Point hover
and broad candidate searches stay cache-only for LiDAR; coverage previews use
categorical clutter. The headless signal-at-point diagnostic also stays
cache-only and includes `surface_status` for each evaluated serving or rejected
node. A rejection before evaluation, such as a node outside its configured
range, has no surface status. P.1812 does not acquire these ITM overlays.

## Ambient noise settings

In **Advanced**, configure the network's ambient noise floor under **Settings →
Ambient Noise Settings** (or via **Configure Ambient Noise…** under Propagation in
Application Preferences). Changes are fully undoable (`Ctrl+Z`) and invalidate
affected link evaluations and coverage cache entries:

| Setting | Default | Valid range | Effect |
| --- | ---: | ---: | --- |
| **Model in-band traffic** | On | On/off | Enables or disables modeled unlicensed in-band traffic across all shared spectrum bands. |
| **433 MHz ISM occupancy reference** | 10.0 dB | 0.0–30.0 dB | In-band traffic reference seed in dB above kTB at density index 1.0 (433.05–434.79 MHz). |
| **863–870 MHz SRD occupancy reference** | 8.0 dB | 0.0–30.0 dB | In-band traffic reference seed in dB above kTB at density index 1.0 (863.0–870.0 MHz). |
| **902–928 MHz ISM occupancy reference** | 12.0 dB | 0.0–30.0 dB | In-band traffic reference seed in dB above kTB at density index 1.0 (902.0–928.0 MHz). |
| **Receiver desense** | 6.0 dB | 0.0–20.0 dB | Receiver desensitization from nearby high-power transmitters at density index 1.0; set to 0.0 dB for filtered receivers. |
| **Population weight** | 0.20 | 0.0–1.0 | WorldPop population density contribution to the source density index vs land cover. |
| **Reference density** | 3,000 | 500–10,000 | People/km² mapping to 1.0 source density index (dense urban). |

The in-band traffic and adjacent-band desense terms apply only when the chosen
frequency is inside one of the three listed shared-band ranges. Selection is
by frequency, not license status: an amateur channel inside a listed range gets
that branch too. Outside those ranges, the P.372 man-made-noise term remains
separate, but the shared-band terms are absent. Occupancy seeds are assumptions,
not measured traffic; see [In-band traffic on shared bands](../concepts/link-budget-and-noise.md#mechanism-2-in-band-traffic-on-shared-bands).

In **Ambient Noise Settings**, expand **Atmospheric noise (20–30 MHz)** and
choose **Prepare bundled P.372 atmospheric data**. Set calendar month and UTC
hour; receiver coordinates come from each evaluated location. **Disable
atmospheric component** restores the legacy floor. Pinned offline coefficients
are verified on the worker. Compatible measured floors retain precedence.

MCP `configure_atmospheric_noise` accepts `session_id`, `enabled`, `month` and
`utc_hour`. See [atmospheric assumptions](scientific-models.md#p372-atmospheric-noise-at-2030-mhz).

See [Choosing a propagation model](../concepts/propagation-models.md),
[From transmit power to fade margin](../concepts/link-budget-and-noise.md), and
[Clutter, LiDAR, and canopy density](../concepts/clutter-and-lidar.md).
