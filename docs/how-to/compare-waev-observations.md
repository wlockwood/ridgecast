# Compare Waev observations with RidgeCast (experimental)

Use **Waev Comparison** to see how RidgeCast's predicted received signal levels
and receiver noise floors compare with observations in a Waev RF dataset. The
two comparisons help you investigate whether a discrepancy is in the predicted
signal, the receiver's noise floor, or both.

**Experimental:** This feature, including the site-settings solver, is still being
refined. Switch to **Experimental** mode to use it. Treat comparisons and suggested settings as starting points for
investigation. Check station matches, radio settings, data coverage, and the
limitations below before applying changes or relying on the results.

## Review Field Evidence

In **Experimental** mode, choose **Analysis → Field Evidence…** or open **Field Evidence…**
from Waev Comparison. This separate, read-only study leaves the network and
antenna settings alone. Select the original file again even if you already
opened it in Waev Comparison.

1. Confirm you have the owner's permission. Under **Recording details for the
   next import**, enter known hardware, maximum clock error in milliseconds
   and maximum position error in metres. Leave unknown values blank. Permission
   and recording details reset after each successful import.
2. Choose **Waev JSON…** for a Waev RF dataset v1 or **Field CSV…** for a
   UTF-8 RidgeCast field recording v1. A minimal invented reception looks like

   ```csv
   event,event_id,sender,receiver,time,rssi_dbm,lat_deg,lon_deg
   reception,r1,alpha,beta,2026-01-01T00:00:00Z,-87,1,2
   ```

   IDs are case sensitive. A reception records hearing a transmission in that
   direction. Missing rows or sequence numbers cannot establish failed delivery.
   The coordinates here locate the reporting receiver in WGS84 decimal degrees.
   The panel limits files to 8 MiB, CSV data to 50,000 records, station IDs
   to 4,096 distinct values and station-to-node comparisons to 8 million.
3. Check accepted, ambiguous, excluded and unmatched counts and the reasons
   for missing observations. Use **Next** and **Previous** to review stations.
   Waev uses the `waev_id` node attribute or the first 16 hex digits of a valid
   64-digit `public_key`. CSV uses the exact `field_id` attribute. Only a unique,
   consistent identifier can select an enabled radio automatically. Conflicting
   identifiers need review. Compare names, hardware and distance for up to
   eight candidates including nearby radios within 500 m. **Confirm** a
   candidate, enter a stable numeric project node ID or **Exclude** the station.
   Markers and disabled radios cannot be confirmed. Exclude a previous
   association before reassigning its node.
4. Optionally select the receiver and **Join GPX…** for an authorized file
   with one recorded track. Both error bounds are required and must include
   alignment error and movement during that interval. Only unique exact
   timestamps supply missing receiver positions. Gaps stay empty. Joining
   another track replaces this one. A matched radio alone cannot establish
   where the observer was.
5. **Save private bindings…** writes a new local v1 JSON file containing
   station IDs, your choices and recording and network checksums. Keep it in a
   private folder outside sync. Close the panel to clear the in-memory review.
   To resume, load the recording and choose **Restore bindings…**. Changed
   recording bytes, station identities, positions, radio settings or assigned
   systems invalidate saved choices. Map visibility, range circles and link
   recalculations preserve matching decisions and track joins. While the study
   is open, a change to station or model inputs pauses review. Undo the change
   and choose **Check again** to recover your review, or reload the recording.
   Enter uncertainty details and join any track again after loading a file.

Field Evidence keeps the recording, track and bindings out of default project
bundles, web maps and project sync. Check the **Station export preview** before
choosing **Export station summary…**. By default the new JSON file contains a
version, numbered station labels and review status. Clearing **Pseudonymize**
includes original IDs. Clearing **Omit coordinates** includes a single known
recording or catalog location per station where available. The summary omits
event history, track data, project node IDs and hardware. Patterns can still
identify a person. Obtain separate permission to share.

### Compare predictions

To [test a receiver adjustment on withheld observations](validate-field-observations.md),
reserve those observations **before** comparing. Inspecting the full set of
received-power errors makes this recording unsuitable for a fresh test.

Choose **Compare predictions** after reviewing the stations. This uses the
current study's radio, antenna, propagation, land-cover and ambient-noise
settings on a worker. Only cached data is used. If necessary, prepare terrain
for the area first. An unavailable path appears with its exclusion reason.
The worker tries at most 4,096 distinct directional paths per pass and retries
once if opening cached data changes the inputs. A later cache change marks
the previous report historical. **Cancel** keeps your previous comparison.

Here is an invented Field CSV v1 example. A monitoring record certifies
**continuous listening and complete logging** from its start through the
instant before its end. Split windows around downtime. Record one transmission
per intended receiver and attempt. Give each event its own ID. Use RFC 3339
timestamps with a known offset. Supply the actual clock error before loading.

```csv
event,event_id,sender,receiver,channel,packet_id,attempt_id,time,end,lat_deg,lon_deg,rssi_dbm,snr_db,noise_dbm,frequency_mhz,bandwidth_hz,snr_reference
monitoring,w,,beta,one,,,2026-01-01T00:00:00Z,2026-01-01T00:01:00Z,,,,,,,,
transmission,t,alpha,beta,one,p,1,2026-01-01T00:00:10Z,,,,,,,,,
reception,r,alpha,beta,one,p,1,2026-01-01T00:00:11Z,,1,2,-100,10,-110,915,125000,receiver_floor
```

**Link delivery** counts uniquely matched receptions within two seconds of
an explicit send. Sender, intended receiver, channel, packet and attempt must
match. Use the actual emitting radio for a relay hop. Each receiver counts
separately. The entire two-second interval, expanded on both ends by twice
the declared per-clock error, must fit within continuous monitoring. Unknown
clock error, errors above 1,000 ms, overlapping attempts, timing ambiguity
and gaps in logging leave outcomes unknown. A partial reception prevents
counting a miss only if every known identifier matches and the reception time
could fall inside the expanded two-second window. Missing timestamps cannot
rule out a match. A receiver-only recording
has no delivery rate. Six receptions from eight eligible sends means 6/8 even
if ten sends were logged. This checks one radio hop. It cannot establish
end-to-end delivery, acknowledgments or collision causes.

**Received power** uses the matched transmitter location unless a uniquely
joined eligible send supplies its position. CSV comparisons need the receiver
position from the recording or GPX, position error at most 50 m and clock
error at most 1,000 ms. Waev uses the receiver catalog position with a
declared position error at most 50 m. Check that this represents a fixed
installation. The measurement frequency must agree with the pair's channel
within 1 kHz. Waev supplies frequency and bandwidth from its channel. An
opaque CSV channel ID alone cannot establish frequency.

Use **Reception** and **Attempt** to inspect the original record and direction.
**Locate transmitter** and **Locate receiver** center the map at the evaluated
coordinates. Use offline mode to avoid revealing the area through tile requests.
The error is predicted received dBm minus measured RSSI in dBm. Predicting
−95 dBm for a −100 dBm reception overpredicts by +5 dB. **RSSI group** shows
the signed mean (bias), signed median, median and mean absolute error, and
95th percentile absolute error. Compare counts across transmitting and
receiving sites, distance bands, receiver hardware groups and terrain
conditions. These are heard-only samples. Weak or missing signals may be
underrepresented.

Leave unknown measurement columns blank. `noise_dbm` is the observed receiver
floor. The report also shows the modeled floor and the effective floor after
any applicable project override. A site measurement stays at its site. Its
age is checked against one timestamp shown in the report for all paths and
retries. Comparing again checks for expired measurements at the new time.
Only use `snr_reference=receiver_floor` when the recorded SNR refers to total
receiver input noise in the stated bandwidth. SNR errors require a complete
effective floor and bandwidth within 0.5% of the modeled receiver's noise
bandwidth. Waev SNR lacks this declaration and remains descriptive. A Waev
station noise aggregate has unknown frequency and bandwidth. The panel shows
it separately and omits it from comparisons and CSV rows.

**Export redacted CSV…** writes a new v1 file with numeric measurements,
predictions, errors and outcomes. It omits identifiers, timestamps, positions
and free text. Row order and radio values can still reveal patterns. Review
the file and sharing rights before sending it anywhere.

## Open a comparison

1. Open the network you want to compare. Switch to **Experimental** and open
   **Analysis → Waev Comparison (experimental)…**.
2. Obtain a Waev RF dataset export as a local JSON file from whoever produces
   the dataset; RidgeCast does not create or download the export. Choose **Load Waev
   JSON…** and select it. RidgeCast checks the file's `format` field for
   `waev-rf-dataset/1` and reports an error if the format is incompatible.
   Check the **Link dates** and **Noise dates**
   and look for a **prototype** label, which comes from the export. Compare the
   dates with known installation or configuration changes: older observations
   may describe different equipment. Expand **Dataset caveats** when available
   to read the source's limits before interpreting the comparison.
3. Imported stations appear as orange preview dots, even before any links are
   calculated. Hover a dot to see its Waev ID, role, and advertised location.
   **Fit Waev stations** centers the map on them. Select a station under **Nodes**
   and choose **Show selected on map** to find one site. **Show Waev stations on map**
   hides or restores the preview. Closing the workbench leaves it visible;
   opening another network clears it. Preview dots are not saved nodes.
4. Choose **Compare**, then review the station matches under **Nodes**. You can
   match stations before running any link calculation.
   Review **Close pairs** and use **Accept close pairs** to match several
   existing nodes at once. See [Match existing radios](#match-existing-radios)
   for the distance checks and how to resolve competing matches.
5. To add a station as a network node, select it under **Nodes** and choose
   **Add selected station as node**. **Add unmatched stations as nodes** skips
   existing and conflicting identities, including IDs on disabled nodes. It
   holds stations within 100 m of an available node for review, even before
   the first comparison. If you know two radios share a site, add the separate
   station individually.
   New nodes retain the Waev ID and role as custom attributes. Their names are
   IDs, and the repeater type and radio settings use RidgeCast defaults. Review
   them before analysis. Use **Edit → Undo** to reverse the addition in one edit.
6. To compare observed values with modeled signal and noise, run
   **Analysis → Recalculate → All Links**, wait for it to finish, and choose
   **Compare** again. In **Basic**, you can instead use
   **Settings → Recalculate All Links & Coverage**, then switch back to Experimental.
   Use **Links** for signal comparisons and **Noise** for receiver noise.
   After terrain or settings changes, rerun **All Links** and then choose
   **Compare** again. Use **Cancel** to stop an active load or comparison.

## Match existing radios

**Matched** shows saved identities and accepted session assignments. A unique
`waev_id` [custom attribute](../reference/controls-and-shortcuts.md#table-columns-and-custom-attributes)
on an enabled node matches the station's 16-character hexadecimal ID. RidgeCast
also recognizes the first 16 characters of a 64-character hexadecimal
`public_key` attribute. New online imports with a valid `public_key` field
save that prefix as `waev_id`. A saved ID takes precedence over location.

For older networks without those IDs, open **Nodes → Close pairs**. The default
**Maximum separation** is 5 m. Each station and node must be each other's
nearest available choice. In both directions the next choice must be at
least 25 m farther away and at least twice as far. Two radios at the same
coordinates can still be different devices.

- Review names, node numbers and distances. Increase the separation up to
  100 m if your recorded positions are approximate. **Accept close pairs**
  uses every qualifying pair across all pages for comparison and solving.
  **Undo last batch** restores the previous assignments until you make an
  individual change or accept another batch.
- **Needs review** includes competing matches, suggestions beyond the chosen
  separation, conflicting assignments and IDs on disabled nodes. Select a
  station to see up to eight suggestions within 500 m and choose **Assign**.
  **No candidate** lists stations without a nearby option. Expand **All
  enabled network nodes** to choose a more distant radio.
- Assignments apply to this session. **Clear manual mapping** removes one
  assignment and lets a saved ID match again. Changing matches refreshes
  the comparison and clears any solver proposal. To keep an association
  for future imports, save the station ID on the node as `waev_id`.

## Search for site settings

After loading the dataset and matching both ends of observed links, open
**Solver**. It evaluates the measured paths directly, so you can start before
running **All Links**. **Roofs and towers** tests closely spaced low heights
starting around 5 ft (1.5 m) and includes 100, 125, and 150 ft towers.
When the best mount uses the site's original height reference, the solver
also checks heights up to 1.5 m above and below it in 0.5 m steps, within
the preset limits. A new tower above 12 m needs a larger improvement to
justify the extra height. This preference for shorter mounts weakens as the
site gains measured peers, up to four peers. Hearing the same peer in both
directions counts once. Current heights remain candidates, including existing towers.
Choose **Custom range** to set your own minimum, maximum, and step in meters.

These heights use each radio's current reference, ground or surface. For an AGL
height on a mountaintop, RidgeCast adds the mounting height to the local terrain
elevation.
For radios with no saved height, height reference, or system, **Test
above-surface mounts where height is unknown** also tries the current default
height above the modeled local surface. For example, the solver can try 6 m
above a modeled roof as well as ground-referenced heights. Surface heights can
come from LiDAR or from a land-cover estimate for the area.

Enable **Try provisional roof mounts at sparsely measured sites** to test a
short mast above the modeled surface at sites with one or two measured
peers. This fixes their height for the search. It applies to sites with no
saved height, height reference, or radio system. Every usable profile at
the site must agree that it is in developed
land cover with a modeled surface above ground and at most 20 m tall. Developed
open space is excluded. The default mast is 1.5 m (about 5 ft) above the surface.

The preview labels these heights **provisional roof**. They represent the
selected mounting assumption. Their entries show no height agreement score,
since fixing the height in each fit would give a misleading agreement count.
The apply button counts provisional roofs in your selection.

Under **Radio settings to fit**, **Power and gain** is the default. At each
height the solver prefers **22 to 30 dBm** transmit power and **5 to 8 dBi**
antenna gain, both in 0.5 dB steps. You can change both ranges.

- **Allow exceptions to preferred radio ranges** starts on. The solver also
  tests lower settings down to 10 dBm and 0 dBi in half-decibel steps and
  considers each site's existing values. It flags estimates outside the
  preferred ranges. Fitted gain is always nonnegative.
- Clear this option to require the listed steps for every adjustable radio
  setting. A narrow range can force heights to a search limit. Check the
  withheld error before accepting those estimates.

If you know the transmit power, choose **Antenna
gain** to keep power fixed. Choose **Transmit power** if you know the gain,
or **Keep power and gain** to fit heights alone.

Every matched site with at least one usable direction participates. A peer
is another site on a measured path. The preview lists changed sites first,
then sites that kept their settings. Check how many peers heard each site
and how many it heard.

- Gain affects both directions. Transmit power affects only outgoing signals,
  so a site with incoming readings alone keeps its configured power.
- With outgoing readings alone, 1 dB more power has the same effect as 1 dB
  more gain. The preview shows the sum before losses. For example, 20 dBm
  and 4 dBi give the same 24 dBm sum as 22 dBm and 2 dBi at the same mount.
  Even with both directions, different
  combinations across the network can produce the same signal levels.
- Estimates from one or two peers are especially uncertain. Small steps give
  finer choices, but cannot establish the installed equipment. Sites with
  only noise readings or excluded paths keep their settings.

The step is the spacing between tested values. A height range of 3 to 15 meters
with a step of 6 tests 3, 9, and 15 meters. The solver tests values at that
spacing up to the maximum, which is included only if a step lands on it. The
same ranges apply to every matched radio. Each site can choose a different
combination. The configured height remains an option unless a provisional
roof fixes the mount. To require one radio value, set its minimum and maximum
equal and clear **Allow exceptions to preferred radio ranges**.

**Maximum passes** limits how often the search revisits each site.
Choose **Solve network settings** to search on a background worker. **Cancel**
stops it. Changing the settings cancels a running search and clears the
proposal. Solving produces a preview. You choose which sites to apply.

The progress count is the number of height-dependent paths checked, including
paths with unavailable inputs, not a percentage. The search uses directional
RSSI observations at the network's center frequency; it does not fit noise
floors or infer failed links. The solver itself does not download data. It
reads terrain and any enabled land-cover, surface, and coarse-obstruction data
already on disk for each path. An area the LiDAR survey index has confirmed has
no surface data counts as complete. Before fitting, the solver checks each
matched direction and excludes paths whose starting prediction cannot be
evaluated with complete data. The result shows the number excluded; expand
**Excluded measured links** to see each direction and why it was excluded.
The list and **Prepare measured paths** control appear after a solve finds
unavailable directions, including when none can be used.

- **Missing data** (terrain, land cover, surface, or coarse-obstruction data not
  on disk). Choose **Prepare measured paths** to download and prepare the data
  for these paths on a background worker, then solve again to include them.
  **Cancel** stops the preparation. Data your download settings or offline mode
  do not allow stays missing.
- **Both stations at the same location.** There is no path to model, so these
  directions always stay excluded.
- **Observed RSSI exceeds the free-space budget.** RidgeCast checks the most
  favorable current or candidate radio settings at the advertised path length,
  with 12 dB of allowance for departures from ideal free-space conditions.
  A reading above that limit stays visible in the comparison and is excluded
  from the fit. Check station locations, matches, and radio settings if you
  expect a direction to pass this check.
- **No model result.** The propagation model could not evaluate the path;
  preparing data does not help.

If no matched direction is usable, the search stops, names the first excluded
direction and its reason, and still lists every excluded direction so you can
prepare them. See also [prepare data for offline
use](work-offline-and-manage-caches.md). The solver keeps each measured path's
profile for the whole search and handles up to 10,000 measured directions. A later candidate whose path cannot
be evaluated is skipped; it cannot lower the error by omitting a link.
The **Only comparable** filter changes the displayed comparison rows; it does
not restrict the solver's matched directional RSSI observations.
Each range accepts up to 64 values. Fine height steps can take longer because
each new height pair requires a path calculation. Power and gain choices
reuse that calculation.

The solver adjusts one site at a time using its included incoming and outgoing
measurements, starting with sites that have the most readings. The solver gives
small discrepancies less weight. With exceptions enabled, moving outside
the preferred ranges adds a penalty that grows with the square of the
distance from the range. A 3 dB departure in gain costs as much as a 6 dB
departure in power. Sites with just one peer have an extra penalty for
leaving the preferred ranges. A weaker penalty favors the configured values. With
exceptions off, the solver favors allowed values near the current settings.
Each site pays these penalties once, so several consistent readings can
justify larger changes. The solver
favors fewer changes when scores tie. It stops when no settings change or the
pass limit is reached. It can settle on a local optimum.

The reported mean absolute errors count every dB of error equally and
exclude these preferences. Use the withheld error to check whether the fit
helps predict other paths.
The initial error uses each site's current settings, including its configured
height reference. With Longley–Rice and land cover enabled, RidgeCast also shows
the starting error with modeled clutter attenuation removed at the same physical
antenna heights. A lower terrain-only error can point to mismatched antenna
placement or unrepresentative clutter heights. The proposal uses the configured
propagation model and land cover.
To inspect the existing link calculation, see the **Links** comparison and its
matched-sample error. Its included links can differ from the solver's if some
current predictions are unavailable, so the two errors may not be directly
comparable. The final error is the mean absolute difference between predicted
and observed RSSI. The same
observations are used both to fit and assess the result. Similar
RSSI values can result from many combinations of power, gain, height and missing
environmental detail, so the proposed values are not proof of the installed
equipment. Evidence quality, radio configuration, and missing links matter.

With **Validate on withheld paths** enabled, RidgeCast repeats the fit five
times. Each fit leaves out a different group of measured station pairs. Both
directions of a pair stay in the same group. The withheld score uses predictions
for pairs left out of that fit. If this error increases, RidgeCast warns that the
fit predicted withheld paths less accurately. Check the station matches and
try holding known radio settings fixed. A proposed height shows how many
eligible fits found the same reference and came within 4.5 m (about 15 ft)
of that height. Fits
that cannot vary the height, including those with no remaining measurements
at that site, are omitted from its agreement count.

The withheld score can also show two measurement diagnostics. The receiver
comparison estimates a residual correction from other measured paths into a
receiver with at least four training peers. The attenuation comparison holds
current heights and radio settings fixed and estimates shared terrain and
clutter loss factors with Longley–Rice. These scores describe detected links
in this export. Apply uses the physical proposal and the configured
propagation model.

### Review heights and apply node overrides

For each adjustable mount, **heights within 1 dB of best** shows how many
tested heights fit nearly as well and the lowest and highest of those heights.
RidgeCast keeps the other sites at their proposed settings and refits allowed
power and gain at each height. It compares mean absolute RSSI error on the
site's measured paths without fitting preferences. The range can have gaps.
It can even exclude the preferred estimate. A broad range or a range that
reaches a search limit means the readings give little precision on that side.
A single qualifying height does not prove the installed height. Fixed roofs
and separate surface trials have no sweep.

With exceptions enabled, **With preferred radios** shows which of those
heights still meet the same error threshold using the preferred settings at
this site. This line appears when the preferred ranges narrow the choices.
If none qualify, check the station match and equipment before applying.

**Mean predicted minus observed** is the average signed difference on paths
involving the site. A positive value means the observed signals were weaker
on average. Check station matches, obstructions, and cable losses. This
difference is never applied as a setting.

1. Check the proposed **above ground** or **above surface** reference and
   compare the heights with installation records. Check the included paths
   when comparing errors from different runs.
2. Under **Node overrides**, all fitted sites start selected. Use **Clear
   selection** and check individual sites to apply a subset. Selection spans
   pages. The scores describe the whole proposal and can differ for a subset.
3. Leave **Pin all fitted values, including inherited matches** checked to
   save the height, height reference, and fitted radio settings on each
   selected node. These values will stay in place if the shared system
   profile changes. Clear it to override only fields whose values change.
   Fixed radio settings and transmit power at receive-only sites stay untouched.
4. Choose **Apply as node overrides**. RidgeCast leaves shared profiles alone,
   saves the node edits together, and recalculates links. Recalculate coverage
   separately. **Edit → Undo** restores the previous overrides and inheritance
   together. Recalculate links and coverage as needed after undoing.

Changing the network or solver settings invalidates the proposal.

## Interpret signal and noise

**Only comparable** starts enabled independently on **Links** and **Noise**.
It shows rows with both observed and modeled values for RSSI or noise. Clear
it on either tab to see all observations, including rows without a usable
model value. The summary still counts only rows with paired values.

### Links

Read each link as **sender → receiver**. Waev's directional RSSI is the signal
level recorded by that receiver. RidgeCast's received signal level (RSL) is its
prediction for the same direction. Both are in dBm. Traffic in the reverse
direction can have a different received level. The comparison uses only Waev
values with an identified direction and calculates a delta only where the
channel center frequency matches the RidgeCast network frequency (within
1 kHz, to absorb rounding) and the modeled level is available. Center frequency is the only radio compatibility
check. Receive bandwidth, modulation, transmit power, antennas, and equipment
settings can differ and affect RSSI. **Delta** subtracts the modeled level from the
observed level. For example, −95 dBm observed and −100 dBm modeled gives +5 dB.
Waev's observed SNR uses the reporting radio's noise reference. RidgeCast's
modeled margin subtracts its effective receiver noise floor from the predicted
signal. Read the two values separately because those references can differ.
The export describes received packets, so a missing observation does not
establish that a direction failed.

Check the Waev evidence and the RidgeCast result status before using a difference
to guide calibration. The example export ranks its evidence as proven
(zero-hop radio evidence), then corroborated, then inferred (path evidence).
These are the source's labels, not a guarantee that the measured value describes
the current installation; check the source's caveats and dates as well.
RidgeCast can compare evaluated links below the display cutoff when the
calculation retained their results. A pruned, unavailable, or uncached direction
may have no predicted level to compare.

### Noise

Each Waev noise row describes an observer's receiver. The observed value averages
its available daily noise readings using the reported heartbeat weights.
**Modeled** is RidgeCast's calculated receiver floor. **Effective** is the floor
RidgeCast used for that receiver's link calculation. A compatible measurement
configured in the node profile can change the effective floor. **Delta**
subtracts the modeled floor from the observed floor. A positive delta means
the observer reported a higher noise floor than RidgeCast modeled.

The Waev noise series gives no measurement frequency or noise bandwidth. A
difference can reflect how the observer was configured as well as how RidgeCast
modeled the environment. Check radio settings, antennas, and the evidence for a
path before making calibration changes. See [From transmit power to fade
margin](../concepts/link-budget-and-noise.md) for how receiver bandwidth and noise
affect the calculation.

### Comparison summaries

The signal summary uses observed RSSI and modeled RSL. The noise summary uses
observed noise and the modeled noise floor. Both calculate each residual as
observed minus modeled, in dB.

- **Matched sample** counts rows with both values available and finite. Each
  eligible directional signal row or observer noise row counts once.
- **Median delta** is the middle residual after sorting, or the average of
  the two middle residuals when the count is even. A positive median means the
  observations generally read higher than the model for those rows.
- **Mean absolute delta**, also called mean absolute error, averages the size of each residual regardless of
  sign. Large positive and negative errors both increase it.

The summaries describe the available matched observations. Received-packet
sampling favors directions where radios heard packets, Waev noise comes from
observers that reported it, and unmatched or unmodeled rows do not enter the
summaries. A small error in this subset leaves performance elsewhere in the
network uncertain. Check which links and receivers contribute before using a
summary to adjust model settings.
