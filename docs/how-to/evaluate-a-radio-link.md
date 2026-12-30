# Evaluate a radio link

Use Link Profile to inspect the path, compare the two radio directions, and review
antenna-height proposals before changing your network. A positive modeled margin
or clear Fresnel zone (the ellipsoid around the direct line of sight that carries most of the radio wave) does not guarantee a working field link.

## Open and check the endpoints

1. Configure the intended radios, frequency, gains, losses, receiver bandwidth,
   noise figure and antenna mounting heights. See [Configure network nodes](configure-network-nodes.md)
   for site and radio-system settings.
2. Click the first site on the map, then **Control-click** the second (**Command-click** on macOS) to select both and preview a path if they are not already linked.
3. Right-click the link or an available provisional path and choose **Show Link Profile**.
4. Wait for the background terrain and optional LiDAR preparation. **Cancel
   preparation** stops the request. Use **Refresh profile** once preparation is idle
   if you need to request a fresh profile.

With a profile ready, both **Basic** and **Advanced** offer **Path**, **Heights**,
**View…** and **Fit path**.

In 3D, you can open **Directed Link** by clicking a line, then choose **Show Link
Profile**. To inspect a pair before it has a link in either map view, right-click the transmitter
and choose **Start Path Here**, then right-click the receiver and choose
**Inspect Path to This Site**. Right-clicking a site outside the selection
selects it alone. You can switch map views between the two clicks.

The initially selected source is **A**, at distance zero. The target is **B**, at
the path end. Cyan **A** and magenta **B** endpoint cards identify each site,
even when names match. Hover a card to see mounting height, ground elevation
and antenna elevation. The card shows the mounting reference in both modes.
The **Advanced** hover details also include surface elevation. The plot labels keep each endpoint identity
beside its marker when it is in view.

Mounting heights are **above ground** or **above surface**, according to each
site's configured reference. For example, a 3 m Surface mounting height on a
20 m roof above 100 m ground places the antenna at 123 m elevation; the same
Ground mounting height places it at 103 m. Equal mounting heights do not imply
equal antenna elevations.

## Read geometry and the plot key

The plot keeps an always-visible, noninteractive key for marks currently drawn.
Open the default-collapsed **Legend & layers** drawer for checkboxes for
all layers, including hidden ones. Ground, obstacle surface, line of sight and
the 60% boundary start visible. Full Fresnel, beams and sea level start off. A
proposed-height overlay appears when available. Unsupported beam shapes explain
why they cannot be shown. Beam edges show −3 dB boundaries and a dashed
boresight; the small fan at an antenna shows the true angle. The plot can
exaggerate vertical distances, so use the fan or equal scale to read angles.
Faint beam edges indicate that the antenna's azimuth points away from the path.

The obstacle surface uses a neutral band by default. Enable **Land-cover colors**
in **Legend & layers** to color it by class and reveal the class key. Surface
colors identify land-cover class, not measured-versus-estimated provenance.

The direct ray and Fresnel clearance answer different questions. A path can have
an unobstructed direct ray and still miss the 60% Fresnel target. Geometry uses
the existing 4/3 effective-Earth assumption. Zero-radius endpoints are excluded
from Fresnel ratios and checked separately for antenna placement. Invalid or
incomplete numeric profiles cannot claim clear geometry.

Click the plot to pin a sample in **Path**. Inspect distance from both endpoints,
physical ground and surface elevations, class, direct-ray gap and signed 60%
boundary gap. Negative gap means intrusion. **Go to limiting obstruction**
frames the smallest signed 60% boundary gap, shown by the diamond. **Go to
minimum ratio** targets the sample with the lowest clearance ratio; the two
locations can differ. **Select exact sample** contains the numeric sample
control. Point-level measurement provenance is not retained in the profile.

Choose **Locate Sample in 3D** to center the selected sample on the map. The
diamond defaults to the limiting obstruction until you select a sample. The
cyan ray uses the accepted profile geometry. Turn on **Preview proposed
geometry** in **Heights** to compare the proposed ray in magenta.

### Inspect clearance in 3D

Open the path menu below **LiDAR / DSM** in the 3D compass panel. It becomes
available after the selected link has an accepted profile.

| Display | What to look for |
| --- | --- |
| **Path off** | Hide the inspected path and diamond. Network links keep their own visibility settings. |
| **Chord** | Compare the straight line between the antenna tips in Earth-centered space. It has no atmospheric correction. |
| **RF ray** | The cyan centerline applies the profile’s effective Earth radius. This is the default. |
| **Ray + F1** | Green rings and rails show the full first Fresnel zone. Zoom in and tilt the view to see where terrain enters it. The profile’s 60% clearance test uses a smaller radius. |

**Preview proposed geometry** adds the magenta trial ray in either RF mode.
The green envelope stays tied to the accepted antennas. **Prior profile**
means inputs have changed since the calculation. **Fallback** means at least
one path sample used a substitute elevation. Hover the warning to see the
count and sources. **Relief** stretches the displayed path and ground
together. Set it to **1× True scale** to judge proportions and use the profile
values to check clearance before changing a mast.
The [model limitations](../reference/model-limitations.md) explain the transform.

## Compare both radio directions

The top summary cards show the predicted margin and active receiver reference
for **A → B** and **B → A** (highlighting the weaker direction); hover a card for
its received level and reference floor. In the **Path** inspector, use the
**A → B** and **B → A** buttons under **Radio budget** and expand **Budget
breakdown** to inspect EIRP, path loss, receive gain, received level, and the
labeled receiver reference for each direction. Radios, alignment, model terminal
behavior and receiver noise can make one direction weaker. The receiver reference
distinguishes modeled noise, measured noise, receiver baseline and an explicit
rated-sensitivity comparison. Environmental noise penalties explain the retained
floor and are not subtracted again from its margin.

**Unknown** margin means a required receiver or propagation input is unavailable.
One direction can be Unknown while the other direction and the plot remain
usable. Missing requested noise does not silently substitute rated sensitivity.
Use your radio's requirements and field measurements to judge acceptable margin;
there is no universal positive-margin pass rule.

## Allow for microwave weather

> **Experimental.** Microwave weather is available in Experimental mode. It
> assumes one rain rate and uniform air along the path. Verify its results.

In Experimental mode, open **Microwave weather (experimental)** in Link Details, Directed Link or the **Path**
inspector in Link Profile. First verify line of sight, terrain quality and
the receiver reference for the chosen direction. On a link above 5 GHz with
a valid budget, RidgeCast starts from the available margin. Otherwise the panel
asks for a separate scenario. Enter the carrier and the receiver margin **before**
rain and gas losses. The initial 18 GHz and 20 dB are examples.

A separate scenario also lets you explore frequencies outside the network
control's range. Supply a budget appropriate to that frequency, including your
actual antenna gains, path loss and receiver requirement. Changing the scenario
leaves the network, propagation settings, clearance plot and routing unchanged.
The inputs are shared between link windows for this session. Recheck them when
changing paths. The profile supplies the ray elevation. A window without that
value displays the level-path assumption.

1. Enter **R0.01** in mm/h. This is the one-minute rain rate exceeded for
   0.01% of a typical year. The initial 25 mm/h is illustrative. Alternatively,
   extract the annual R0.01 text matrix from the
   [ITU-R P.837-8 supplement](https://www.itu.int/rec/R-REC-P.837-8-202509-I/en)
   and choose **Load P.837 grid**. Use the 0.125° numeric matrix without headers,
   1,441 rows from −90° to +90° and 2,881 columns from −180° to +180°,
   separated by whitespace, up to 96 MiB. RidgeCast interpolates at the
   great-circle midpoint. It reads the local file without any download.
2. Choose annual availability between 99% and 99.999%. Set polarization tilt
   to 0° for horizontal, 90° for vertical or 45° for circular.
3. Set representative dry-air pressure, temperature and absolute humidity
   for the path. Select **Calculate availability**.
4. Read the gas loss and the rain reserve for the target. A negative remaining
   margin is the shortfall. For example, a 20 GHz horizontal 10 km path at
   25 mm/h needs about 17.87 dB for rain at 99.99%, plus about 1.09 dB for gas
   with the example atmosphere.

The calculation uses [P.838-3](https://www.itu.int/rec/R-REC-P.838-3-200503-I/en)
for specific attenuation, [P.530-19](https://www.itu.int/rec/R-REC-P.530-19-202509-I/en)
section 2.4.1 for effective rain distance and exceedance, and
[P.676-13](https://www.itu.int/rec/R-REC-P.676-13-202208-I/en) Annex 1 for the
gas spectrum. Gas tests use [published validation values](https://itu-rpy.readthedocs.io/en/latest/validation/itur676_12.html).
The study accepts terrestrial paths up to 60 km and carriers above 5 through
175 GHz. The availability estimate inverts the annual rain curve after subtracting
gas loss. It reports bounds outside the supported percentage range. It excludes
multipath, wet snow, variation along the route and non-weather outages.

For local roof estimates, load a [building layer](inspect-a-viewshed.md#try-estimated-building-heights)
in Viewshed, then refresh Link Profile. The radio budget shows the number of
profile samples using this estimate. The layer applies only to point studies.

## Inspect frozen data and refresh

The bordered **Path** and **Heights** tabs organize inspection and actions.
**Budget breakdown** and **Endpoint installation** are separate detail
disclosures; **Compare antenna heights** opens the Heights tab.

Switch to **Advanced**. Open **Inputs** or choose **Details** beside the
provenance and LiDAR badges to inspect the retained DEM source summary,
prediction model, and surface status, along with disclosures for **Endpoint radios & mounting**,
**Receiver references & ambient noise**, and **Surface & DEM preparation
diagnostics**. Elevation-data coverage
and LiDAR obstacle-surface availability are separate. Usable probe counts describe
sample availability, not survey confidence or an exact percentage of path length.
Unavailable LiDAR cells use categorical land-cover clutter estimates. Basic
shows a compact notice when the profile reports a LiDAR limitation.

Geometry, budgets, heights, beams and CSV export share one accepted profile and
its frozen inputs. Background cache arrivals do not change that displayed result.
**Refresh profile** starts a new generation to include newly available data. A
retained prior result is explicitly read-only while refreshing. Changed radios,
sources, policies or document ownership invalidate pending results and height
proposals; late completions cannot replace the newer request.

## Compare and apply antenna heights

Open **Heights** and choose Source/A, Target/B, Both equal or Both independent.
The search may lower an existing mounting height; raise-only and separate endpoint
limits are not included in this release.

1. Select **60% Fresnel clearance** for the geometry target, or **Forward margin:
   A → B** and enter a target fade margin in dB (`-30.0` to `60.0 dB`) for the captured forward receiver reference. Margin solving is
   unavailable when its required budget is Unknown; clearance solving remains
   available. Forward-margin solving does not guarantee the reverse direction.
2. Set the maximum mounting height relative to each site's Ground or Surface
   reference, then choose **Solve heights**. **Cancel search** discards pending work.
3. Review current/proposed/change values, resolved antenna elevations, both
   proposed margins and **Preview proposed geometry**. The current geometry
   remains faintly visible behind the proposed ray and 60% boundary.
4. With a current, editable profile and a valid proposal, choose **Apply
   heights to network**. This updates the endpoints in the proposal. Undo
   with **Control+Z**.

The finite search reports the lowest satisfying **tested candidate** in its search
order, not an exact continuous optimum. Single/equal modes use 0.5 m steps through
a maximum of 60 m, and 1 m above that. Independent mode uses 1 m through 40 m and
2 m above that, testing minimum total height first. The actual step is shown.
**Target not reached within these limits** reports the best tested proposal.
The Heights tab also reports canceled searches and worker errors. Changing
goals, endpoint choice, limits, inputs or refresh invalidates the proposal.

## View, export and guide

**View…** switches between **Straight ray / curved terrain** and **True terrain
elevations / curved ray**, or enables **Equal horizontal and vertical scale**.
The elevation y-axis labels display stacked units without decimals, with your
currently selected units on top and the equivalent units below.
These display changes do not rerun propagation. **Fit path** and double-click
restore framing. Wide windows place the inspector beside the
plot; narrow windows place a scrolling drawer below it.

In Basic or Advanced, choose **Export… → Copy profile CSV** when a profile is
available and no export is running. RidgeCast copies the accepted profile on a
background worker.
Its columns are `distance_m,ground_elevation_m,clutter_height_m,surface_elevation_m,land_cover_class,drawn_ground_m`.
Physical ground/surface values are invariant across projections; only
`drawn_ground_m` follows the view. **Export… → Copy frozen inputs** copies the
accepted profile's model, sources, radios, and receiver references as plain text
for use alongside the CSV.

**Guide** opens the floating Link Profile Guide alongside the window, in the
available space beside the window and follows it as you move or resize it. On
small screens the guide favors placements that keep the Profile toolbar
reachable. Drag the guide to place it yourself. Reopening returns it beside the
window. **Show guide when Link Profile
opens** is a separate saved preference. Dismissal lasts for that opening,
including pair changes and refresh. Closing Link Profile closes its guide.

Estimated clutter and incomplete surface data can miss local obstacles. Confirm
important paths using installation details and field measurements. See
[Propagation settings](../reference/propagation-settings.md),
[Choosing a propagation model](../concepts/propagation-models.md), and
[From transmit power to fade margin](../concepts/link-budget-and-noise.md).
