# Model limitations

RidgeCast is a planning tool, not a substitute for field surveys, regulatory
review, frequency coordination, or safety analysis.

- Desktop [Traffic Simulation](../how-to/analyze-packet-delivery.md#traffic-simulation)
  estimates received powers from project antennas, transmit powers, fixed
  carriers, terrain and propagation settings. Missing path evidence can make
  outcomes unknown. The receiver and timing model uses SF7, 125 kHz and
  coding rate 4/5. It does not reproduce every modem, receiver noise setting
  or device implementation. Different application channels can still
  interfere. The experimental MeshCore 1.18.0 and Meshtastic 2.7.16.a597230
  models implement selected rules independently. One seed gives one trial,
  with no field calibration. A missing event cannot establish that no
  interferer was present. [MCP traffic studies](mcp-server.md#traffic-simulation)
  use supplied synthetic powers.

- Terrain and land-cover data can be missing, stale, generalized, or inaccurate.
  The [CLI](command-line.md) and MCP server can calculate links with fallback
  elevations even in an empty offline cache. Check sampled source readiness
  before interpreting the result. Unavailable coverage cells remain unknown.
- FCC mailing addresses and ZIP centroids are not necessarily transmitter
  locations.
- [Microwave weather](../how-to/evaluate-a-radio-link.md#allow-for-microwave-weather)
  estimates annual rain and gas effects on a line-of-sight path. It assumes
  one rain rate and uniform air conditions. The result excludes other outage
  causes and does not change routing, terrain-model limits or coverage.
- ITM defaults to the historical typical-ground, continental-temperate,
  vertical, 50/50 preset. Advanced settings change environment and statistical
  loss percentiles, not observed availability. Nonlegacy inputs use CPU and
  bypass fast free-space reachability pruning (the optimization that skips
  obviously unreachable links from free-space path loss alone when its bounds are verified).
- The native terrain-diffraction path is P.1812-inspired, not a complete P.1812
  implementation. It omits clutter loss, complete delta-Bullington diffraction,
  troposcatter, anomalous propagation, and variability.
- The separate complete outdoor P.1812-7 mode uses ITU's advised troposcatter
  correction, explicit refractivity and uniform climatic-zone assumptions,
  physical terminal heights and representative clutter. It excludes optional
  indoor building-entry loss; [its scientific contract and validation](scientific-models.md)
  do not establish geographic data certainty or measured service availability.
- GPU propagation is an interactive approximation, applies only with ITM mode,
  and does not reproduce every CPU ITM effect. The radial preview uses
  single-precision knife-edge diffraction and sampled surface attenuation.
  If an interior terrain sample rises over a metre above the lower endpoint
  ground and intersects the first Fresnel zone, coverage recomputes that
  path with the CPU model. Other paths can still differ in reflection,
  diffraction, variability and clutter transitions. Fast Site Finder retains
  its screening model. Verify decisions with full CPU calculations.
  [Fixture results](performance.md#interactive-preview-and-viewshed) are
  comparisons on synthetic profiles, not bounds on real terrain.
- Starter scenarios use invented elevations, water and land cover at roughly
  100 m spacing. Their shared coordinates are arbitrary. Never combine
  these caches with real survey data or use them for deployment decisions.
- Measured public surfaces depend on LiDAR coverage and acquisition dates.
  Registered aligned DSM/DTM surveys can supply local heights; they require
  matching metre grids and a declared vertical datum. The selected DEM remains
  authoritative, and no vertical conversion or RF density inference is performed.
  Missing measured samples can fall back to modeled or categorical clutter.
- [OpenStreetMap building heights](../how-to/inspect-a-viewshed.md#try-estimated-building-heights)
  are session estimates for viewsheds and detailed link profiles. Missing
  tags, incomplete footprints and coarse sampling can materially change
  clearance. Unmapped cells give no evidence that the ground is clear.
- ESA WorldCover 2021 v200 supplies automatic one arc-second crops and supports
  registered native-resolution crops where NLCD is unavailable or has gaps.
  Their documented RF crosswalk approximates forest type, urban intensity and
  moss/lichen treatment. Unknown classes remain unknown; this does not establish
  equivalent accuracy or resolution to NLCD. Canadian high-Arctic fallback uses
  the 2020 NRCan land-cover map with an approximate NALCMS crosswalk; source
  NoData and locations outside its published extent remain unknown.
- LiDAR return-density ratios are retained for diagnostics but do not alter RF
  attenuation; they are not pulse-penetration measurements.
- A [viewshed](../how-to/inspect-a-viewshed.md) tests geometric line of
  sight on a sampled grid. It omits Fresnel clearance, diffraction, loss
  and changing atmospheric conditions. It uses the observer's local scale
  on a spherical Earth. At high latitudes or large ranges, bearings,
  distances and extrema are approximate. Narrow obstacles between samples
  may disappear. Missing ground interrupts sightlines. Missing optional
  obstruction heights fall back to the next selected layer, then bare earth.
  The FCC points are approximate license addresses.
- The **3D ruler** joins two sampled ground elevations by a straight chord
  in the scene's WGS84 Earth-centered coordinates. Its yellow guide stays
  visible through terrain. It measures neither walking distance nor clearance.
  Elevations are interpolated from the displayed mesh at click time. Zoom in
  for finer detail. RidgeCast uses the terrain heights as supplied without a
  geoid conversion.
- **DSM tint** on the [3D map](../how-to/navigate-and-edit-on-the-map.md#inspect-the-map-in-3d)
  uses the cached obstruction height above ground, shaded by the surface slope.
  It appears at terrain mesh spacing of 40 m or finer. The tint uses the same
  source selection and corridor blending as the 2D layer. Color saturates at
  40 m height. Clear gaps can mean missing measurements or missing ground.
  The colors change neither the elevation mesh nor RF predictions.
- The [3D RF overlay](../how-to/evaluate-a-radio-link.md#inspect-clearance-in-3d)
  displays the accepted clearance model. At distance x along a path of length
  D, it subtracts x(D−x)/(2R) from the linear interpolation of antenna
  elevations. R is 8,493,000 metres (approximately 4/3 Earth radius).
  This places the ray over the displayed terrain without adding another
  curvature correction to the straight Earth-centered chord. The first-zone
  radius is √(λx(D−x)/D), where λ is wavelength in metres. See
  [ITU-R P.526, sections 1 and 2](https://www.itu.int/dms_pubrec/itu-r/rec/p/R-REC-P.526-16-202511-I%21%21PDF-E.pdf#page=5).
  The 32 segments follow the same wrapped longitude interpolation as the
  profile. The rings use local vertical and horizontal offsets. This is an
  approximate visualization with fixed refraction. Use the sampled profile
  for numeric clearance. The displayed relief can have different resolution
  and source coverage. Fallback elevations can conceal obstructions.
- Antenna patterns, local obstructions, feed-line details, interference, and
  regulatory constraints require independent verification.
  Optional analytic vertical taper and imported separable cuts affect RF
  budgets. Adding two normalized cuts in dB approximates a 3D pattern.
  Only the 2D polar plot shows measured azimuth sidelobes and nulls, with
  display clipping below −40 dB. The link profile wedge estimates aim.
  Eligible GPU previews interpolate the original knots at single precision.
  Very steep or indistinguishable knots fall back to CPU gain lookup.
  Full coverage uses the CPU. Verify file orientation, polarization, peak
  gain and operating frequency against the antenna data sheet.
- [Drive-test calibration](../how-to/compare-field-logs.md) fits a single
  transmit-side prediction correction per system from cached, comparable paths.
  SNR uses one entered noise floor. Sampling bias, missing weak packets and
  receiver errors can change the fit. Validate it on an independent log.
- [Repeater conflicts](../how-to/coordinate-repeaters.md) use retained
  directional predictions at the network frequency or a proximity estimate.
  A partial grid can hide overlap. Access codes alone cannot prevent
  interference. Coordination metadata leaves the propagation model unchanged.
- [Radio checks](radio-checks.md) use rated peak power, selected rule
  alternatives and user-supplied traffic. They cannot certify equipment,
  emissions, duty compliance or authorization. LoRa timing assumes an
  explicit header, payload CRC and automatic low data rate optimization.
  Queues, medium access, retries and traffic from other devices must be
  accounted for separately. Hop counts assume compatible radios.
- WorldPop 2020 UN-adjusted constrained population is limited to mapped settlements.
  Missing settlement footprints can omit residents; national adjustments and
  ~100 m cells do not establish local accuracy or reflect changes since 2020.
- Land cover and population are proxies for how built up a site is, not measurements of
  what is transmitting there. They drive all three modeled ambient-noise
  mechanisms: incidental man-made noise (ITU-R P.372 / Hagn), shared-band
  traffic occupancy on shared frequencies, and adjacent-band receiver
  desensitization (blocking).
- On shared bands (902–928, 863–870, 433 MHz), the in-band traffic term is the
  largest contributor and the least defensible: it is a seed level scaled by
  development density, with no survey behind it. It cannot see one busy gateway
  next door, an unusual duty cycle, or a locally quiet band.
- Adjacent-band desense defaults to 6 dB at full urban density as a planning
  assumption. RidgeCast cannot see your filtering or nearby transmitters. Adjust
  it in **Settings → Ambient Noise Settings** using local evidence where available;
  use zero only if you intend to assume no desense, and validate in the field.
- Named co-channel sources can be evaluated in an explicit bounded
  [interference scenario](interference-scenarios.md), using a background-accounting
  policy (choosing whether the baseline noise floor already includes those transmitters,
  explicitly excludes them, or drops the shared-band traffic prior to avoid
  double-counting measurements). Adjacent-channel interference,
  receiver capture, overload and intermodulation remain unmodeled.
- Below 30 MHz, the total ambient noise figure is incomplete because the default
  view shows only man-made noise without atmospheric noise. The optional pinned P.372 component covers
  20–30 MHz, requires month/time/location and omits galactic noise and ionospheric
  propagation. Prefer compatible field measurements where they
  are available.
- Site Finder scores rank candidates under the selected assumptions; they are
  not propagation guarantees.
- Network success probabilities and throughput values depend on configured
  assumptions and are not observed service-level measurements.

See [Choosing a propagation model](../concepts/propagation-models.md),
[From transmit power to fade margin](../concepts/link-budget-and-noise.md), and
[Network analysis](../concepts/network-analysis.md) for interpretation.


## Multi-radio sites and channel screening

The [planner](network-analysis.md#channel-and-tone-planning) uses a weighted
greedy assignment and up to four improvement passes. Co-located pairs have
weight 16, solved neighbors 4 and other nearby pairs 1. A co-channel pair
costs 10, compatible access adds 2 and adjacent channels cost 3, before
weighting. The score screens carrier proximity and access reuse. It cannot
predict receiver desensitization, duplexer isolation or intermodulation.
Different squelch codes cannot remove RF interference. Use named co-channel
scenarios for a signal and interference budget. No legal allocation or route
continuity is guaranteed.

Limits are 1,024 enabled radios, 100,000 conflict pairs and 512 combinations.
Coverage across bands represents the best available service with suitable
equipment. Redundant radio counts can include multiple antennas on a single
tower. Check common site failures separately. Tunable nodes use home-band
noise samples for network-wide link solving. Use a detailed link report for
the actual pair frequency. Repeater Chain assumes a common carrier for
every hop. It cannot plan a frequency translation along the route.


## Network site optimization

[Portfolio results](../concepts/site-portfolios.md) use the CPU radial
coverage model at the reported grid size. Gaps between rays, missing
terrain and unknown land cover can affect rankings. WorldPop density
is sampled at grid centers. Area and population deltas estimate ground
service and cannot predict individual reception. The backbone model
assumes existing radios are available entry points. Failure scenarios
remove one new mast at a time. They do not model shared outages, traffic
capacity or simultaneous failures. The search compares multiple weights
and local swaps. Distinct paths with equal cost and hop counts can have
different spatial exclusions, so even a feasible study can require
different candidate or spacing choices to find a solution. Review actual access, permits, mounting
and channel compatibility before adopting a plan.
