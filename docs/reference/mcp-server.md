# MCP server

`ridgecast-mcp` exposes RidgeCast's planning engine over the
[Model Context Protocol](https://modelcontextprotocol.io). It runs headless and
shares the desktop application's caches with the [CLI](command-line.md). To set it up, see
[Drive RidgeCast from an AI assistant](../how-to/drive-ridgecast-from-an-ai-assistant.md).

Distances are metres, frequencies MHz, power dBm, gain dBi, and margins dB
throughout. Angles are degrees true.

`start_interference_scenario` runs a cancellable CPU job with up to 64 named
co-channel transmitters and explicit overlap/background assumptions, reporting
desired/background/source powers, legacy SNR and scenario SINR separately.
See [scenario inputs and policies](interference-scenarios.md). The ordinary
`evaluate_link` response remains unchanged.

`configure_atmospheric_noise(session_id, enabled, month, utc_hour)` selects
verified bundled P.372 14.3 atmospheric coefficients for 20–30 MHz with measured
floors retaining precedence. `change_settings` accepts
`propagation_model: "itu_r_p1812_7_outdoor"` plus validated `p1812_complete` inputs for
the complete outdoor P.1812 CPU backend. Exact revisions, supported inputs and
scientific gates are documented in [optional scientific CPU models](scientific-models.md).

---

## Invocation

```
ridgecast-mcp [--allow-dir <PATH>] [--cache-dir <PATH>] [--offline] [--gpu] [--limitation-log <PATH>] [--workspace <DIR>]
```

| Option | Default | Effect |
| --- | --- | --- |
| `--allow-dir` | current working directory (`.`) | Directory allowed for file reads and writes (repeatable) |
| `--cache-dir` | the desktop application's cache root | Terrain, land-cover and population cache root |
| `--offline` | off | Never download, and never send an address to the geocoder; uncached data is reported unavailable. A client cannot turn downloads back on |
| `--gpu` | off | Use GPU acceleration where the propagation model allows it |
| `--limitation-log` | `docs/review/mcp-limitations.md` | Where `report_limitation` appends |
| `--workspace` | the working directory | Folder `terrain_config.json` and `landcover_sources.json` are read from |

`--workspace` matters because those two files choose which download mirrors and
local raster files the engine uses. The desktop application reads them from its
working directory, and so does the server by default, so that both share one
configuration. If the server is started in a folder you do not control, pass
`--workspace` naming one you do. The server prints which workspace files it
loaded to standard error at startup, and `server_capabilities` reports them.

A saved Work Offline setting in the workspace also locks downloads off.
When a separate cache is named, the performance log is kept under that root.
The process exits with code 2 for argument errors and 1 for startup or runtime
failures. Tool errors are returned over MCP while the server is running.

The limitation-log path is relative to the server's working directory, not the
executable. The same default applies to source and packaged servers. Parent
directories are created on first report; an unwritable path makes that report
fail. For a package or client launched elsewhere, set an absolute path in a
writable user-owned folder, for example
`--limitation-log C:/Users/YourName/RidgeCast/mcp-limitations.md` on Windows.

The protocol runs on standard input and output. Diagnostics go to standard
error, so nothing the engine prints can corrupt the protocol stream.

The server never calls `register_main_thread`. A thread registered there skips
terrain downloads and solves links serially, which would silently produce empty
results. See `crates/ridgecast-engine/src/engine/terrain.rs`.

## Allowed folders and path safety

Every path and directory argument passed to any tool is validated against a shared containment and extension policy:

- **Repeatable `--allow-dir <PATH>` flag**: Configures the folders that tools are allowed to access. When omitted, access defaults to the current working directory (`.`). Pass `--allow-dir` multiple times to grant access across multiple directories.
- **Network and device path rejection**: Network paths and device namespaces are rejected outright (`\\host`, `\\?\`, `\\.\`, `/dev`, `/proc`, and Windows reserved DOS device names such as `CON`, `NUL`, `AUX`, `COM1`–`COM9`, `LPT1`–`LPT9`).
- **Real path resolution and containment**: All paths are resolved to their canonical real paths (the parent folder for new writes). The resolved location must sit strictly inside an allowed folder, preventing directory traversal and symlink or junction escapes.
- **Extension allowlists per tool**: Tools enforce strict extension allowlists on files they read or write:
  - `open_network`, `save_network`, `merge_network`: `.ridgecast`, `.json`, `.yaml`, `.yml` only.
  - `export_links_csv`: `.csv` only.
  - `save_coverage_artifact`, `load_coverage_artifact`: `.rccov` only.
  - `export_site_candidates`: `.json` for `source_path`; `.csv` or `.geojson`/`.json` for `destination`.
  - `import_radio_mobile`: path prefix without extension or `.csv`.
  - `import_site_list`: `.txt`, `.csv`. `import_vector_layer`: `.kml`, `.kmz`, `.geojson`, `.json`, `.gpx`.
  - `import_antenna_pattern`: `.csv`, `.msi`, `.pln`, `.ant`, `.adf`. `import_legacy_terrain`: `.bil`.
  - `export_project_bundle`, `open_project_bundle`: `.rcbundle`.
  - `export_chirp_csv`: `.csv`. `export_geojson_link`: `.txt`. `start_site_finder` `results_path`: `.json`.

## Sessions

GIS, coverage and gap exports validate their final filenames as well as the
output folder, including GeoTIFF `.tfw` sidecars. Existing symbolic-link
destinations are refused. Replacing a hard-linked filename replaces that entry
without changing its other aliases. With `overwrite: false`, publication refuses
a destination created by another writer after the initial check. These exports
stage all outputs and roll back earlier publications after an ordinary error;
publication is atomic per file, rather than across the whole set after a crash.

A session is one network held in memory, addressed by an opaque handle.

- **Nothing is opened implicitly.** There is no equivalent of the application's
  startup behaviour, which reopens the network the previous run had open.
- **Nothing is written implicitly.** Edits change memory only.
- Handles are strings such as `first-network-1`. Do not parse them.
- At most 32 networks can be open at once. Opening or creating another fails
  until one is closed with `close_session`.

| Tool | Arguments | Result |
| --- | --- | --- |
| `open_network` | `path` | Handle and summary. Reads .json, .yaml, .yml inside allowed directories. Notes when legacy string node IDs were migrated on load |
| `create_network` | `frequency_mhz?` | Handle for an empty network. Frequency 1–6000, default 910.525 |
| `list_sessions` | — | Summary of every open session |
| `describe_network` | `session_id`, `include_nodes?`, `include_links?` | Totals, extent, system profiles, and optionally nodes and links |
| `save_network` | `session_id`, `path`, `overwrite?` | Written path (.json, .yaml, .yml only; inside allowed directory). Fails on an existing file unless `overwrite` is true |
| `close_session` | `session_id` | Whether unsaved changes were discarded |
| `merge_network` | `session_id`, `path`, `groups?` | Counts, plus notes on skipped names, renamed profiles and frequency mismatch |

`describe_network` also lists the network's `vector_layers`.
`include_nodes` defaults to true; `include_links` to false. Opening a network
restores any directed links saved in that file. A newly created network has no
calculated links. Saved links may reflect older radio inputs or model settings;
solve again when those assumptions change.

Merging matches nodes by name. An incoming node whose name already exists is
skipped, never duplicated or overwritten. Imported nodes are modelled at the open
network's frequency, which the result states when the two differ.

## Nodes

Nodes are referred to by numeric ID, exact name, or shortname. An ambiguous name
is an error naming the candidates rather than a guess.

| Tool | Arguments | Result |
| --- | --- | --- |
| `add_nodes` | `session_id`, `nodes[]` | Assigned IDs and a description of each change |
| `update_node` | `session_id`, `node`, changed fields | Each change in words |
| `remove_nodes` | `session_id`, `nodes[]` | Removed nodes; every link touching them goes too. All-or-nothing: an unknown or repeated node removes nothing |

Each entry in `nodes[]` needs `name`, `lat` and `lon`. Everything else is
optional and inherited from the system profile: `shortname`, `role`
(`repeater`, `user`, `marker`), `system`, `enabled`, `is_backbone`,
`tx_power_dbm`, `rx_sensitivity_dbm`, `antenna_gain_dbi`, `antenna_height_m`,
`antenna_height_reference` (`ground` or `surface`), `antenna_azimuth_deg`,
`coverage_range_m`, and `shared_risk_groups` (shared tower, generator, backhaul,
or other failure labels). Omission preserves existing risk labels on update;
an explicit empty array clears them.

Every node is validated before any is added, so a bad entry does not leave the
network partly edited. Antenna heights are limited to 0–1000 m and coverage
ranges to 100–500 000 m. Names are limited to 200 characters and shortnames to
64, and neither may contain line breaks, tabs or other control characters; the
same rule applies to system profile IDs and names.

An empty patch is refused rather than silently doing nothing. Supplying
`antenna_azimuth_deg` also makes the antenna directional, and the bearing wraps
into 0–360.

Edits that change position or radio parameters clear the calculated links and
report `links_invalidated`. Label and visibility changes do not.

## Queries

| Tool | Arguments | Result |
| --- | --- | --- |
| `query_point` | `lat`, `lon`, `population_radius_m?` | Elevation and its source, land-cover class with clutter, cached measured surface, population density |
| `terrain_profile` | `from_lat`, `from_lon`, `to_lat`, `to_lon`, `samples?` | Per-step elevation, class and clutter, plus the highest point and source shares |
| `terrain_readiness` | area | Tiles still needed by resolution, and whether the area is ready offline |
| `resolve_place` | `query` | Online US street-address candidates, an offline state center for orientation, or an explicit unresolved result |

`population_radius_m` defaults to 1000; a point sample of a population raster is
noisy, so density is averaged over a circle.

`samples` accepts 2–2000 and defaults to roughly one sample per 30 m, matching
the coarsest terrain source. `terrain_profile` describes the ground only and says
nothing about whether a radio path works.

`elevation_source` reports which dataset answered. A value of
`fallback (no data)` means the number should not be trusted, and
`elevation_is_measured` is then false.

`surface_elevation_m` and `measured_obstruction_height_m` come from cached LiDAR
only. Absent values mean no surface has been prepared there, not that nothing is
standing there.

An area is either `bounds` (`min_lat`, `min_lon`, `max_lat`, `max_lon`) or all of
`centre_lat`, `centre_lon` and `radius_m`. A radius produces the enclosing square
box, not a circle, and is capped at 200 km. An under-specified area is refused
rather than defaulted.

These `terrain_readiness` examples describe an area centered on Ballard in
northwest Seattle. Both put the area fields directly in the arguments object.

```json
{"bounds":{"min_lat":47.624,"min_lon":-122.451,"max_lat":47.714,"max_lon":-122.317}}
```

```json
{"centre_lat":47.669,"centre_lon":-122.384,"radius_m":5000}
```

Other tools using this area shape can require additional fields, such as a
session ID. Use their argument tables alongside the area fields.

### Place resolution

`resolve_place` handles US street addresses, through the Census locator, plus a
table of US state centres for a two-letter abbreviation.

**Anything else is the caller's responsibility.** City names, businesses, parks and
landmarks return `resolved: false` and are not going to resolve: RidgeCast holds no
point-of-interest dataset and adding one would mean another outbound service to
cache, rate-limit and document, to do a job the calling agent is better placed to
do - it can ask the person to confirm, which this layer cannot.

Because that is a division of responsibility rather than a defect, an unresolvable
name **does not** set `limitation`, and a caller should not file one. Doing so every
time would bury the findings that matter. `limitation` is set only when the
geocoding service itself is unreachable, which is a genuine failure worth recording.

A state abbreviation resolves to a state centre, accurate to hundreds of kilometres.
It is useful for orienting a map and never for siting a radio.

When the server is offline, addresses are not sent to the Census locator. They
come back unresolved with guidance to supply coordinates, and without
`limitation`, because offline was the operator's choice. State abbreviations
still resolve.

## Link evaluation

| Tool | Arguments | Result |
| --- | --- | --- |
| `evaluate_link` | `session_id?`, `from`, `to`, `frequency_mhz?`, `reference?`, `endpoint_antenna_height_m?` | Full budget in both directions |
| `start_interference_scenario` | `session_id`, `from`, `to`, `frequency_mhz`, `background_policy`, `interferers` | Job handle for desired-vs-co-channel SINR; see [interference scenarios](interference-scenarios.md) |
| `signal_at_point` | `session_id`, `lat`, `lon`, receiver overrides | Which nodes serve a point, and how well |
| `solve_antenna_height` | `session_id?`, `from`, `to`, a target, `raise?`, `max_height_m?`, `reference?`, `frequency_mhz?` | The heights the path needs |

An endpoint is `{node}` (needing `session_id`) or `{lat, lon}`. A node reference
takes precedence when both are given.

Coordinate endpoints use the generic test radio: 1.5 m above ground, 22 dBm TX,
0 dBi antenna gain, −100 dBm sensitivity, and 2 dB system loss. This is not the
waist-height pocket-node default in the app's **Coverage → Edit test radio**.
`endpoint_antenna_height_m` overrides their height; named nodes keep their own
resolved radio settings.

`reference` selects what the margin is measured against:

| Value | Meaning |
| --- | --- |
| `noise_floor` (default) | A modelled noise floor for the receiver's location and land cover |
| `sensitivity` | The receiver's rated figure, ignoring local noise. Optimistic wherever man-made noise exists |

`evaluate_link` reports `forward` and `reverse` separately. A link is usable only
when `link_closes_both_ways` is true: asymmetric antennas, system losses and noise
environments routinely make one direction fail.

`fresnel_clearance_ratio` below 0.6 is an obstructed path even when the budget
closes, and `fresnel_clearance_is_adequate` reflects that threshold.
`has_line_of_sight` requires a full clear zone.

`signal_at_point` considers the nearest 24 eligible enabled nodes with resolvable
radio profiles, then skips paths whose configured coverage ranges exclude the
point. It reports serving nodes and rejected nodes with reasons. Rejected nodes
include range skips and unavailable calculations as well as valid RF results
that fail to close. It returns a plain-language `verdict`, the
`receiver_description` it assumed, and an additive `evaluation_scope` object:

| Field in `evaluation_scope` | Meaning |
| --- | --- |
| `eligible_node_count` | Enabled nodes with resolvable radio profiles |
| `considered_node_count` | Nearest eligible nodes selected before range filtering |
| `node_limit` | Maximum number considered, currently 24 |
| `omitted_by_cap_count` | Eligible nodes outside that nearest subset |
| `skipped_by_range_count` | Considered nodes excluded by their configured ranges |
| `attempted_node_count` | Paths for which a calculation was attempted |
| `evaluated_node_count` | Paths returning a valid RF result, including ones that do not close |
| `unavailable_node_count` | Attempted paths with unavailable data or another calculation error |
| `all_eligible_nodes_evaluated` | Whether every eligible node returned a valid RF result |

Eligible nodes equal considered nodes plus cap omissions. Considered nodes equal
evaluated paths plus range skips plus unavailable paths; attempted paths equal
evaluated paths plus unavailable paths. An empty serving list rules out only
successfully evaluated paths, and cannot establish absence of service when paths
were omitted, skipped, or unavailable. If zero paths were evaluated, the result
gives no RF answer. Use explicit `evaluate_link` calls for other plausible nodes.

Receiver defaults are the generic test radio above; override
with `receiver_antenna_height_m`, `receiver_antenna_gain_dbi` and
`receiver_tx_power_dbm`.

This is the intended answer to "what coverage is there at one address", and is
seconds rather than the minutes a coverage map takes.

### Antenna heights

`solve_antenna_height` is the inverse of `evaluate_link`: instead of asking
whether a path closes at the heights given, it asks what heights would make it
close. It reuses one terrain profile across every height it tries, so it answers
inline.

Give exactly one target: `target_margin_db`, or `aim_for_fresnel: true` for 60%
first-Fresnel-zone clearance. A margin is usually the honest choice, since
closing a link is not the same as making it reliable.

| Argument | Default | Notes |
| --- | --- | --- |
| `raise` | `both_equal` | Also `source`, `target`, `both_independent` |
| `max_height_m` | 60 | 1–1000. A solve that cannot reach the target below this reports failure rather than proposing a mast nobody will build |
| `reference` | `noise_floor` | As for `evaluate_link` |

The result reports the proposed heights against the original ones, the margin and
clearance they achieve, and whether the target was met. The heights are what the
radio needs; whether a structure that tall can be built there is a separate
question, which the assumptions state.

## Links and analysis

A network file stores nodes and any saved directed links. Links are derived
results: opening restores them, but does not prove they match current inputs.
Call `solve_links` when they are absent or radio/model assumptions have changed,
then save explicitly to retain the refreshed results. Analyses require calculated
links; merely opening a file does not trigger a solve.

| Tool | Arguments | Result |
| --- | --- | --- |
| `solve_links` | `session_id` | Job handle. On success the session holds the links |
| `describe_links` | `session_id` | The links as a whole: counts, margins, extremes, connectivity |
| `analyze_network` | `session_id`, `analysis`, plus per-analysis arguments | A named result with the assumptions it used |

`solve_links` replaces whatever links the session held, because those were solved
against a network that may since have changed. It reports the directed links that
closed, split into pairs that close both ways and pairs that close one way only -
a one-way link is not a usable link. Expect minutes, and a LiDAR download first
where measured surfaces apply.

### Describing the links

`describe_links` answers the questions people ask about a network's links without
returning every one of them - a 70-node network has hundreds, and reading them is
not the same as understanding them. It reports:

| Field | Answers |
| --- | --- |
| `directed_links`, `two_way_pairs`, `one_way_pairs` | "How many links do we have?" |
| `margin_min_db`, `margin_median_db`, `margin_max_db`, `bands` | "How strong are our links?" |
| `strongest`, `weakest`, `longest` | The extremes, named rather than just measured |
| `most_marginal` | Where the network is closest to breaking, weakest first |
| `most_connected` | "What is our most connected node?" |
| `nodes_with_no_links` | Nodes nothing reaches |

`two_way_pairs` is the count that matters: a pair closing one way only looks like
connectivity on a map and is not, which is why `one_way_pairs` is reported
separately rather than folded into a total.

`most_connected` ranks by two-way neighbours first. A one-way neighbour is not
somewhere traffic can go, so it should not lift a node above one with real
connections.

Bands use the network's own thresholds, so "Good" here means the same as it does
on a coverage map of the same network.

### Analyses

| `analysis` | Answers | Needs |
| --- | --- | --- |
| `backbone_connectivity` | Which nodes have a two-way path to a hub, and how far | A backbone hub |
| `critical_nodes` | Nodes whose loss would split the network, worst first | A backbone hub |
| `critical_links` | Links whose loss alone would split the network, weakest first | A backbone hub |
| `best_route` | The single best route between two nodes | `source`, `destination` |
| `independent_routes` | Node, edge, or shared-risk independent routes and cuts | `source`, `destination` |
| `node_failure` | What losing one node would cut off | A backbone hub, `failed_node` |
| `full_n_minus_one` | Every node's failure in turn, ranked by impact | A backbone hub |
| `compare_builds` | [Compare builds](network-analysis.md#compare-builds) on fixed links and service masks, with all candidates removed from the baseline | 1–10 distinct enabled nonhub repeater `candidates`, all-radio two-way `coverage_id`, baseline hub and solved links unless local |
| `group_outage` | [Shared dependency outages](network-analysis.md#shared-dependency-outages) with exact member IDs and service losses | A backbone hub, `risk_groups` and current all-radio two-way `coverage_id` |
| `throughput` | End-to-end rate along the best route | `source`, `destination`, `phy_rate_bps` |
| `facility_service` | Named facility service before and after an optional node failure | A backbone hub, authored facility inventory |
| `rank_candidates` | Coverage, population, resilience, route, and facility gains from each candidate independently | A noncandidate backbone hub, `candidates` |

Shared arguments:

| Argument | Default | Notes |
| --- | --- | --- |
| `minimum_margin_db` | Saved profile, otherwise 0 | Fade margin a link needs to count as usable; raising it prunes marginal links |
| `route_goal` | Saved profile, otherwise `fewest_hops` | Also `highest_reliability`, `strongest_weakest_hop`, `lowest_latency`, `lowest_airtime`, `hybrid` (currently costed the same as `lowest_airtime`) |
| `route_limit` | 3 | 1–10 listed independent routes; the exact node/edge count is separate |
| `independence_mode` | Saved profile, otherwise `node` | `node`, `edge`, or `risk` |
| `ignore_endpoint_risk` | `true` | Routes inherently share endpoints; set false to include their risk labels |
| `risk_pool_cap` | 64 | 1–128 candidate routes for the bounded risk search |
| `phy_rate_bps` | Saved profile, otherwise unknown | Uniform fallback in bit/s; zero explicitly means unknown |
| `latency_ms_per_hop` | Saved profile, otherwise unknown | Uniform assumed delay in ms/hop; zero is a real zero cost |
| `latency_unknown` | `false` | Explicitly override saved uniform delay with unknown |
| `service_direction` | Saved profile, otherwise `two_way` | `two_way`, `downlink`, or `uplink` |
| `exact_contention`, `sweep_articulation_only` | Saved profile, otherwise false | Bounded exact contention and fast N-1. Fast N-1 tests every enabled site when an accepted link between enabled sites is one-way. |
| `coverage_id` | — | Required for `group_outage` and `compare_builds` with current two-way coverage of all enabled radios together. Optional for `full_n_minus_one`, `facility_service` with a failed node or `rank_candidates`. |
| `placement` | — | For `compare_builds` only, optional [Site Finder constraints](../how-to/find-and-validate-a-site.md#placement-constraints). Omit for an unscreened comparison. |
| `kit_budget` | 2 | For `compare_builds`, include all combinations through this many kits (0, 1 or 2). A zero-kit run still requires proposals to define the baseline. |
| `build_objective` | `cells` | For `compare_builds`, rank gains by `cells`, `population` or `facilities`. Incomplete objectives leave `ranking_available` false and rows ordered by kit count and IDs. |
| `local_service` | `false` | For `compare_builds`, skip inter-site links and count local repeater service. The coverage requirement still applies. |
| `risk_groups` | — | For `group_outage`, an array of 1–64 unique case-sensitive labels, e.g. `["Feed A", "Tower B"]` |
| `joint_outage` | `false` | Set true to remove all selected groups together. Otherwise each group gets its own row. |
| `as_job` | `false` | Return a cancellable job handle. Build comparisons, group outages, facility service and candidate ranking always run as jobs. |

Explicit arguments override saved assumptions, including zero and false. The
report includes `resolved_profile` and the authored directed inputs, so its
assumptions can be reproduced. Poll jobs with `job_status` and cancel with
`cancel_job`; canceling leaves the session unchanged.

`independent_routes` returns `max_route_count`, `count_is_exact`, `truncated`,
node/edge cuts, shared intermediate nodes and risk labels. Node and edge counts
are exact even when the route list is capped. Risk counts are lower bounds;
`search_bound_reached` and warnings identify bounded searches.

### Authored analysis inputs

Use `edit_analysis_inputs` to persist a version 1 `analysis_profile`, replace a
`facilities` array, or patch `links`. These inputs survive link recalculation,
save/reopen, merge, and node ID compaction. Omitted fields preserve existing
values. `facilities: []` records an empty inventory; `clear_inventory: true`
records unavailable inventory. `clear_profile: true` restores legacy defaults.

```json
{
  "session_id": "SESSION",
  "analysis_profile": {"version": 1, "name": "Winter", "minimum_margin_db": 10, "direction": "two_way", "phy_rate_bps": 1200, "latency_ms_per_hop": 5},
  "links": [{"source": "Hill", "target": "Town", "channel_id": "primary", "radio_id_from": "radio-a", "radio_id_to": "radio-a", "phy_rate_bps": 600, "latency_ms": 8, "latency_provenance": "Assumed relay delay"}],
  "facilities": [{"id": "clinic", "name": "Town clinic", "lat": 40.0, "lon": -105.0, "service": {"mode": "graph_node", "node_id": 2}}]
}
```

Link `source` and `target` accept node IDs, names, or shortnames. Reverse links
need their own entry. Rates use bit/s and delays use milliseconds. Omitted
rate/delay fields preserve overrides; list them in `clear_fields` to restore
the uniform fallback. `remove: true` removes the pair's whole input record.
Radio labels are scoped to their endpoint node. Without labels RidgeCast
conservatively assumes a shared radio/medium.

An RF facility uses `service: {"mode":"rf_point", "receiver": <NodeProfile>,
"two_way":true}` with explicit receiver RF settings. Both directions must pass
at the same backbone-connected serving site. Missing RF inputs or terrain
remain unknown. See [facility JSON and service rules](network-analysis.md#authored-facility-inventory).

For `rank_candidates`, the baseline excludes every candidate, and each is added
alone. Resilience gain counts fewer disconnected surviving fixed noncandidate,
nonhub targets over identical baseline-node failures. Optional `source` and
`destination` enable exact node-disjoint route gain. Known facility inputs enable
facility gain; coverage data enables coverage/population. Scores normalize the
available dimensions within the run and use the saved profile's
`candidate_weights` (all default to one). Raw gains remain in each row. The
candidate cap is 512. Supply distinct enabled radios and exclude every
backbone hub. Set both route endpoints outside the candidate set or omit
both. Invalid IDs, disabled radios, markers and duplicate candidates are
rejected before a job is launched.

For `full_n_minus_one`, topology determines row order. Use the `service`
object on each row, on each candidate or on a facility result. The shared
`service_study` (schema 2) records direction, margin in tenths of a dB,
contributor IDs, extent and the calculation receipt including method, actual
radius in metres and input and data digests. `eligible_cells` plus
`unknown_cells` equals `study_cells` for a validated grid. `area_km2`
covers confirmed changes only.

For three affected cells with samples of 0, 12 and one missing,
`known_population` is 12, `population_known_cells` is 2,
`population_missing_cells` is 1 and `population_status` is `partial`.
`population_lost` stays `null`. Three measured zeros give 0. Three missing
samples give `known_population: null` and status `unavailable`. A partial
radio or population result is a lower bound. Load the relevant population
tiles. If `omitted_contributors` lists IDs or paths are missing, check the
terrain cache and run `start_coverage` in `two_way` mode for all enabled
radios. Re-run `analyze_network` with the resulting `coverage_id`.

Candidate schema 2 permits `null` for unavailable raw and normalized gains.
When one candidate's gain is unknown, the normalized score for that
dimension is `null` for every candidate because the maximum is uncertain.
Known raw gains remain available.
If a weighted input is incomplete, `ranking_available` is false,
`composite_score` is `null` and rows use ID order. Supply the missing
inputs or set unwanted weights to zero. Local footprint gain alone
does not establish backbone reachability.

Nodes are named in results, not indexed. Analyses that reason about reachability
are defined relative to the backbone, so with no node marked `is_backbone` they
report the missing precondition rather than an empty answer. Disabled nodes and
markers are excluded; hidden nodes are included, since hiding is a display
choice.

`strongest_weakest_hop` is usually what "most robust" means: it maximises the
margin of the route's weakest link rather than minimising hops.

Every route reports `weakest_hop` alongside `weakest_hop_margin_db`, naming the
two sites the bottleneck lies between. A margin with no hop attached cannot be
acted on.

`critical_links` is the link counterpart to `critical_nodes`, reported weakest
first: a link that is both the only path across a break *and* marginal is the one
to reinforce. `critical_nodes` reports a `bridge_count`; this names them.

#### The failure sweep

`full_n_minus_one` re-runs reachability once per candidate failure, so it scales
with the node count: expect tens of seconds on a network of any size. It returns
rows worst first, each reporting how many nodes lose backbone service, how the
network fragments, and a `severity` that exists only to give the table a default
order.

Note what it measures. Losing the *only* backbone hub strands everything that
depended on it, so on a network with one hub that hub tops the ranking - which is
correct, and different from an articulation-point analysis. Mark every real
gateway with `is_backbone` for the ranking to mean what you expect.

Pass a `coverage_id` to turn "how many nodes lose service" into "how many people
lose service", which is usually the number that decides anything. The coverage
must evaluate both directions at each site. Run `start_coverage` with
`"direction": "two_way"` and omit the transmitter list to include all
enabled radios, including hidden ones. Any display merge can retain this
evidence. Pass the completed job’s `coverage_id` to `analyze_network`.
A candidate-only run or missing reverse paths leave complete service totals
unavailable. You can still use the graph results.
`measured_service_loss` in the result says which of the two you got.

#### Throughput

`throughput` finds the best route and estimates what it carries, accounting for
hops sharing a medium. It needs `phy_rate_bps`; without one the estimate is
`null` rather than zero, because "the rate was never supplied" and "this route
carries nothing" are different claims. `limiting_hop` names the two sites the
bottleneck lies between.

## Traffic simulation

> **Experimental.** Traffic simulation, channel planning, network optimization, interference scenarios, `compare_builds`, `node_failure`, `full_n_minus_one` and `group_outage` are experimental. Verify their results before acting on them.

Use `simulate_traffic` to ask whether a relay changes the fraction of intended
recipients reached by their deadline. The independent protocol models use
synthetic directional powers. They run offline without firmware or radios.
For analytical route probabilities, use the desktop Packet Delivery workbench.

This example sends a group message along a line of four radios. In the
alternative, the second repeater becomes a receiving companion. Only adjacent
radios can decode, so disabling that relay changes delivery from 100% to 0%.

```json
{
  "scenarios": [{"scenario_id":"relay-v1"}, {"scenario_id":"relay-off-v1"}],
  "seeds": [11, 22, 33],
  "detail_cap": 200
}
```

Pass one scenario for a batch or two for a comparison, baseline first.
The two must have the same scheduled messages, recipients, deadlines,
observation and drain. Seeds are distinct unsigned 64-bit integers and replace
the manifest seed in both variants. Each seed runs once per variant. The
maximum is 32 runs and 512 million declared work units across the job.
`detail_cap` defaults to zero. The cap applies per run, must fit each manifest's
`trace_rows` limit and can total at most 16,384 rows across the job.

Poll `get_simulation_result` with the returned `job_id`, for example
`{"job_id":"simulate_traffic-1"}`. The [job states](#jobs) and `cancel_job`
also apply. On success, check `result.complete` before using the study. A
computation limit leaves diagnostic summaries with an `Incomplete` status,
no trace artifact and no paired estimate. Cancellation returns no result.

`result.summary` schema 1 lists trials in seed order and runs in scenario
order. Each run records the ruleset, time window in microseconds, scenario,
traffic and propagation SHA-256 digests, status, counts and trace limits.
The per-trial `delta` is alternative minus baseline on-time delivery rate.
The `paired_delta` is the mean across seeds, so −1 means a drop of 100
percentage points. Missing evidence, censored delivery, no intended recipients
or any incomplete pair leaves the estimate unavailable (`null`).
With at least two complete trials, `interval_95` gives bootstrap percentiles
from 2,000 resamples of whole paired trials. Copies of a broadcast stay
together. Few seeds give limited evidence even when the interval has zero
width. This measures run-to-run variation only. It cannot establish that
the propagation or protocol assumptions match field conditions.

To request detail, call `get_simulation_result` again with a page selection.

```json
{"job_id":"simulate_traffic-1","trace":{"trial":0,"variant":1,"offset":0,"limit":50}}
```

Indexes start at zero. Read `trace.rows` and continue with `trace.next_offset`
until it is `null`. A page holds 1–100 rows. The server retains the last
eight completed batches with detail, in memory. Radio and message numbers
are local aliases. A truncated trace cannot rule out later events.

### Local traffic inputs

Replace either scenario ID object with `{"path":"study.json","sha256":"…"}`.
Supply the 64 hexadecimal SHA-256 digits of the exact file bytes. The regular
JSON file must be inside an allowed directory and at most 4 MiB. The server
verifies and freezes both inputs before enqueue. Supply a full alternative
including updated powers for changed paths. Live network edits do not alter
a running experiment.

The artifact has three fields, `schema` (1), `scenario` (a v1 manifest) and
`paths`. Supply one path per ordered pair of distinct radios, for example
`{"tx":1,"rx":2,"range_m":300,"power":{"Known":-100}}`. Power in dBm
can also be `{"Bounded":{"lower_dbm":-115,"upper_dbm":-105}}` or
`"Unknown"`. Use opaque positive IDs and byte counts. Keep message contents,
keys and real identifiers out of the file.

| Manifest field | Meaning |
| --- | --- |
| `schema`, `ruleset`, `seed` | Schema 1. Ruleset 1 covers group traffic. Ruleset 2 also supports direct traffic and background load. |
| `endpoints` | 1–64 entries with `id`, `firmware`, `firmware_digest`, `role`, `rebroadcast`, `initial_seen` (empty for cold start) and `radio` containing `profile_digest`, positive `channel` and optional `tx_power_dbm`. |
| `traffic` | Up to 4,096 entries with `id`, `source`, `recipients`, `packet`, `payload_bytes`, `at_us` and `deadline_us`. For unaddressed group load use `background: true` and no recipients. |
| `observation` | `start_us`, `end_us`, `drain_us`. Warm-up precedes the start. End plus drain is at most 600,000,000 µs. |
| `limits` | Maximums are `events` 1,000,000, `pending_events` 100,000, `trace_rows` 100,000, `memory_bytes` 268,435,456 and `work_units` 64,000,000. |

Digest fields are arrays of 32 byte values. Convert the following hex
strings with `list(bytes.fromhex(value))` in Python. The shared radio profile
is `278c9ddd5e028fb7fc6d68d73810ba9eddbac1cee37923c704752ddff64a02a0`.

- `meshcore-1.18.0` uses `6f08cb3c37a2ffa1008fe0907ba3ed1576ea6663736d1772656a044405d81c2a`.
  Use `companion` or `simple_repeater`, null rebroadcast and `group_flood`.
- `meshtastic-2.7.16.a597230` uses `03cee51f70212d6ef43c88e17c331ec59414d80ef905bd17a11456e1c476bbe9`.
  Use `client` or `router`, rebroadcast `all` and `broadcast`. Meshtastic
  broadcast and direct message IDs must fit the unsigned 32-bit packet
  field, from 1 to 4,294,967,295. The server rejects larger IDs before enqueue.

For `packet: "direct"`, specify one recipient and the matching `direct`
object, for example `{"mesh_core":{"path":null,"retry":"none"}}` or
`{"meshtastic":{"next_hop":null}}`. Check confirmation separately from
delivery because the reply can be lost.

### Pair local traffic inputs with a saved build

Use `build_pair` when two local scenario files represent a project's current
build and one of its saved alternatives. This checks which radios participated.
The project supplies **no** simulated power, channel, timing, receiver or
traffic data. Prepare and review both sets of profiles and directional paths
independently, including any paths affected by a moved or added radio.

1. Save the project with the alternative, then open it with `open_network`.
   Keep its `session_id` and the alternative's numeric `id` from
   `config.alternatives`. Use an unchanged session for this comparison.
2. When preparing the files locally, obtain the two authored digests with
   the engine's preview. The following Rust example assumes a loaded
   `MeshNetwork` named `mesh` and a chosen `alternative_id`.

   ```rust
   use ridgecast_engine::analysis::alternative::{baseline_digest, preview_apply};
   let saved = mesh.config.alternatives.iter()
       .find(|a| a.id == alternative_id).ok_or("Unknown alternative")?;
   let preview = preview_apply(&mesh, saved).map_err(|_| "Review the saved edits")?;
   let baseline = saved.baseline;
   let alternative = baseline_digest(&preview.network, &|| false)?;
   ```

3. For each file, use **every** enabled non-marker radio's numeric node ID
   as its endpoint ID, including hidden radios. For additions, use the
   assigned project ID from `preview.assigned` (proposal ID, project ID).
   Names, map positions, group IDs and proposal IDs cannot substitute for
   radio IDs. Explicitly set `radio.tx_power_dbm` on every endpoint.
4. Pass both files in baseline-first order with their usual `path` and
   `sha256` fields. Add the following object to the same `simulate_traffic`
   request alongside `scenarios` and `seeds`. Replace the placeholders with
   the two 32-byte arrays above and the matching 64-digit file hashes.

   ```json
   {
     "build_pair": {
       "session_id": "example-1",
       "alternative_id": 7,
       "mapping": "enabled_radio_ids",
       "baseline": {"authored_digest": ["…"], "artifact_sha256": "…"},
       "alternative": {"authored_digest": ["…"], "artifact_sha256": "…"}
     }
   }
   ```

This mode accepts up to 64 project nodes per build, including disabled nodes
and markers, and a 4 MiB budget for the authored snapshot, including loaded
geometry and the saved catalog. The server freezes the session before enqueue.
The job checks the saved baseline and expected edits, previews the changes
in memory and rejects mismatched digests or participant sets before any trial.
No edits are applied to the session or file. A successful `result.build_pair`
includes the alternative ID, mapping and verified associations. The file
hashes pin the supplied synthetic evidence. They cannot establish its RF
accuracy. Omit `build_pair` for a standalone study or the named examples.

## Coverage

| Tool | Arguments | Result |
| --- | --- | --- |
| `start_coverage` | `session_id`, plus the options below | Job handle; area and population reached per band |

| Argument | Default | Notes |
| --- | --- | --- |
| `nodes` | every enabled node | Transmitters to compute, by ID, name or shortname |
| `points` | — | Transmitters given as locations rather than nodes. See [Coverage from a place that is not a node](#coverage-from-a-place-that-is-not-a-node) |
| `resolution_m` | 100 | 1–5000. Cell radius, and the dominant cost |
| `range_m` | 8000 | 500–500 000 |
| `angular_resolution_deg` | 1 | 0.1–30. Coarser leaves gaps between rays at long range |
| `direction` | `tx` | See [Transmit and receive coverage](#transmit-and-receive-coverage) |
| `merge_mode` | `max_margin` | Also `best_unit`, `redundancy`, `unique` |
| `merge_modes` | — | Several distinct modes or `["all"]`. The completed job returns `results` with a `coverage_id` for each mode |
| `unique_target` | — | Node ID, name or shortname to highlight in the unique view. The other selected transmitters establish what overlaps it |
| `algorithm` | `radial_sweep` | Use `vertex_grid` to evaluate the hex vertices directly |
| `cell_budget` | — | Exact requested hex radius, with up to 2,000,000 estimated node-cells across all modes |
| `receiver_antenna_height_m` | 1.5 | The assumed receiver, which changes the answer substantially |
| `receiver_antenna_gain_dbi` | 0 | Shared test receiver; system loss is 2 dB |
| `receiver_tx_power_dbm` | 22 | Shared test receiver power, used for uplink coverage |
| `accept_terrain_budget` | false | Proceed past the decoded-terrain budget |
| `include_cells` | false | Return every cell as well as the summary |
| `use_saved_workspace` | false | Replay the selected radios, test radio, direction, coverage algorithm, and RF settings saved in the project |

Use `use_saved_workspace: true` with a saved desktop coverage selection and
omit explicit coverage inputs. The replay uses the current MCP terrain and
propagation settings and checks that the project's registered land-cover rasters
match the engine's. Results report the selected algorithm, direction, merge
mode, and test radio. Desktop visual styling and calculations for selected FCC
locations are outside the saved RF workspace replay.

Coverage limits use each participating radio's effective range, including the
comparison radios in a saved Unique Coverage run. `range_m` in the result is
the project or request default. `minimum_effective_range_m` and
`maximum_effective_range_m` give the actual range limits across the radios.

To compare all views in one run, pass `merge_modes: ["all"]` instead of
`merge_mode`. The server uses one network snapshot and returns four independent
results for export. It computes the modes in order and retains them together
when the comparison completes.

### Exact headless coverage

Supply `cell_budget` to run beyond the normal 250,000-cell and 40,000 km²
request limits at the requested resolution. The estimate counts each node's
footprint, even where nodes overlap, and counts each requested merge mode.
The server reports the estimate before the worker starts. If the estimate
exceeds the supplied budget, the server refuses the request instead of
coarsening it. For example, one mid-latitude radio at 100 km range and a 100 m
hex radius can fit within `cell_budget: 2000000`. Actual radio range overrides
still apply. Exact runs support effective ranges up to 500 km and footprints
below 89° latitude in either hemisphere.

Use `job_status` and `cancel_job` for long runs. For continuous fine detail,
choose `algorithm: vertex_grid`; closely spaced hexes alone won't fix gaps
between radial rays. `include_cells` is unavailable with `cell_budget` or
`merge_modes`. Use the retained IDs to export full-resolution GeoJSON or save a
coverage archive. Pictures and web map overlays have their own pixel budgets.
Terrain preparation is budgeted separately.

Coverage area sums the geographic area of the cells. Population totals are
`null` when no relevant cell has a usable population sample. A total of `0`
can reflect sampled cells with zero population. Each band's
`population_sampled_cells` and the overall `covered_population_sampled_cells`
show how many cells contributed. Compare those counts with the reported cell
counts to identify partial population totals.

| Merge mode | Meaning | Retains serving margins for analysis? |
| --- | --- | --- |
| `max_margin` | Strongest fade margin from the evaluated transmitters at each cell | No |
| `best_unit` | Which evaluated transmitter has the strongest qualifying margin | Yes |
| `redundancy` | How many evaluated transmitters qualify at each cell | Yes |
| `unique` | Visible cells with exactly one qualifying evaluated transmitter | Yes |

Use `best_unit` to calculate a network's serving breakdown before a population
failure analysis; use `max_margin` for a strongest-margin map when that breakdown
is unnecessary. The Best Unit threshold is an absolute minimum margin for the
three modes that retain serving margins, not a winner-versus-runner-up gap.

| Tool | Arguments | Result |
| --- | --- | --- |
| `list_coverage` | — | Retained results, newest first, with the total cells held |
| `drop_coverage` | `coverage_id` | Frees one result's cells |

### Coverage from a place that is not a node

`points` computes coverage from somewhere that is not in the network: a candidate
site, a licensee address, a hilltop. Each entry takes `name`, `lat` and `lon`, and
optionally `antenna_height_m`, `tx_power_dbm` and `antenna_gain_dbi`. They can be
combined with `nodes` in one run.

This exists so that comparing candidate locations does not require editing the
network being asked about. The alternative - add a node, run coverage, remove it -
worked, but left a window in which a save would write an imaginary node into
someone's file.

A place uses the unassigned default node radio rather than the run's receiver.
It does not select or inherit a session system profile, so point candidates and
configured network nodes are comparable only when their radio assumptions match.

Specifically, a bare coverage point resolves the unassigned default node radio,
not a system chosen from the session: 22 dBm TX power, 2 dBi antenna gain, 6 m
height above ground, 0 dB system loss, and an omnidirectional antenna. Its receive
defaults are −100 dBm sensitivity, 125 kHz bandwidth, and an unset/inferred noise
figure. The run supplies frequency and environmental settings; a point can
override height, power, and gain. Supply those overrides when comparing with
sites that use a different system profile.

A run is refused before anything downloads if it would exceed 150 000 cells or
40 000 km², with the arithmetic and the advice to raise `resolution_m` or reduce
`range_m`.

### Retained results

A finished run keeps its cells and returns a `coverage_id`. Exporting a map,
ranking sites by the coverage they would *add*, and the coverage-index analyses all
need the cells rather than the summary, and recomputing minutes of work for each
would be absurd.

Retention is bounded by total cells held, not by a count of results: runs vary by
three orders of magnitude, so a count would either waste memory on large ones or
evict small ones needlessly. Past 600 000 cells the oldest are dropped. The
newest result or comparison is retained together, including exact jobs that
by themselves exceed that threshold.

`has_node_margins` in a listing says whether a result can drive the analyses that
need a coverage index. Here the Best Unit family means `best_unit`, `redundancy`,
and `unique`. A `max_margin` run does not retain per-node margins, so check this
before calculating a run intended for a service analysis.

A retained result records the session it came from. A caller that has since edited
that network should recompute rather than reuse it.

The default answer is a summary, not the raster: cells per band, area per band,
population reached per band, the extent covered, and a count of cells that could
not be answered because terrain was missing while downloads were off. Those last
are holes in the map that are **not** necessarily uncovered ground. Pass
`include_cells` only when the raw map is needed for a small single-mode run.

Areas are hexagonal cell counts times cell area, so they overstate a ragged edge
by up to one cell all round. A cell at or below the marginal threshold is not
counted as covered.

Exceeding the decoded-terrain budget stops the run and reports the size needed
against the budget, plus a `range_m` that would fit.

### Transmit and receive coverage

`direction` chooses which way the signal travels, and the two answers are not
interchangeable.

| Value | Also called | Asks |
| --- | --- | --- |
| `tx` (default) | forward coverage, transmit coverage, downlink | Where these nodes can be **heard** |
| `rx` | reverse coverage, receive coverage, uplink coverage | Where these nodes can **hear** a receiver |
| `two_way` | same-site two-way coverage | Both directions through the same serving node, using the lower directional margin |

They differ whenever the two ends differ in power, gain or antenna height, which
is almost always. A mast with a good antenna can be heard far beyond where it can
hear a handheld answering back. The reverse is possible with a different radio
pairing.

That matters because a network is only usable where **both** hold. Reporting
transmit coverage alone overstates what a user with a handheld will actually
experience, and nothing in a transmit-only figure reveals it. When someone asks
about coverage without saying which, they usually mean both: use `two_way`.
It computes exact separate TX/RX grids on the CPU, joins by serving site before
choosing the owner, and keeps both raw directional margins. Independent strongest
TX and RX owners cannot manufacture service. Missing directional data stays unknown.

### Mapping the gaps

| Tool | Arguments | Result |
| --- | --- | --- |
| `export_coverage_gaps` | `session_id`, `coverage_id`, area, `threshold_db?`, `output_dir`, `base_filename`, `geotiff?`, `overwrite?` | An inverted coverage map |

Writes `{stem}_gaps.geojson`: one polygon per cell that falls short, each tagged
with `gap_rank` matching `find_coverage_gaps`, its `fade_margin_db` and how far
below the threshold it is. A coverage layer shows where a network reaches; this
shows where it does not, which is the map wanted when the question is what to fix.

Cells with no prediction are not drawn, for the same reason they are not counted
as gaps: unknown ground is not a hole, and mapping it as one would show a problem
that may not exist.

## Jobs

Site scans and chain searches run for minutes, so they return a job handle.

| Tool | Arguments | Result |
| --- | --- | --- |
| `job_status` | `job_id` | State, phase, progress, and the result once finished |
| `list_jobs` | — | Running and recently finished jobs, newest first |
| `cancel_job` | `job_id` | Whether it was still running |

Job kinds: `solve_links`, `coverage`, `site_finder`, `repeater_chain`,
`network_analysis`, `interference_scenario`, `export_site_candidates`,
`offline_task`, `save_coverage_artifact`, `load_coverage_artifact`, and
`amateur_refresh`.

Handles are numbered within their kind, so the first scan is `site_finder-1`
whatever else has run. A retained coverage result is `covmap-N`, deliberately
unlike the `coverage-N` of the job that produced it: they are different handle
spaces and confusing them should not be possible.

States are `running`, `succeeded`, `failed` and `cancelled`. Cancellation is
cooperative, so a job can report `running` briefly after being cancelled. A panic
inside the engine becomes a failed job rather than ending the server.

The 32 most recent finished jobs are retained; older ones are dropped, since each
holds its whole result in memory.

### Site search

`start_site_finder` scores candidate cells by the usable coverage a transmitter
there would produce.

| Argument | Default | Notes |
| --- | --- | --- |
| area | required | `bounds`, or centre and radius |
| `resolution_m` | 100 | 10–5000. Dominates cost: halving it roughly quadruples the work |
| `range_m` | 8000 | 500–100 000. How far coverage is evaluated around each candidate |
| `frequency_mhz` | session's, else 910.525 | |
| `session_id` | — | Supplies frequency and the coverage thresholds |
| `transmitter_system_id` | Legacy transmitter | Copy a saved transmitter system by ID/name; requires `session_id` |
| `receiver_system_id` | Legacy receiver | Copy a saved reference receiver system by ID/name; requires `session_id` |
| `sample_mode` | `highest` | Also `centre`, `average`, `highest_land_cover` |
| `use_land_cover_clutter` | true | False makes every result optimistic |
| `grade_by_population` | false | Weights scores by population reached |
| `factor_in_noise` | false | Models each candidate's own noise environment |
| `water_weight` | 0 | 0–1, value of open water relative to land |
| `keep_best` | 15 | 1–200 results returned |
| `results_path` | — | Also save every scored cell as a Site Finder results `.json`, which the desktop app and `export_site_candidates` open. The job result reports it as `results_file` |
| `overwrite_results` | false | Replace an existing file at `results_path` |
| `use_gpu` | false | Legacy ITM environment and compatible radio responses; unsupported inputs fall back to CPU |
| `exclude_coverage_from` | — | A `coverage_id`; ranks candidates by coverage **added** |
| `already_served_at` | `fair` | `marginal`, `fair` or `good` |
| `target_points` | — | Score direct paths to 1–64 targets using the Full quality CPU backend |
| `placement` | — | Optional [placement constraints](../how-to/find-and-validate-a-site.md#placement-constraints), also available on `start_repeater_chain` |

Both commands and `analyze_network` with `analysis: "compare_builds"`
accept a `placement` object. The optional `include`, `exclude`,
`hosts` and `roads` values are vector layer IDs in the selected session.
Use `sample_mode` of `center` for exact host points in Site Finder.
With a host layer, `estimated_cells` is null until the worker validates
distinct points in bounds. The worker applies candidate and directional path
limits to those points before terrain preparation.
Other fields are `require_permission` (boolean), `max_access_m`, `max_slope_deg`,
`max_height_m`, `cost_per_site`, `budget` and `kits`. Omitted limits are off.
For example, `{"placement":{"max_height_m":12,"kits":2,"cost_per_site":100,"budget":200}}`
allows two installations at 100 each. Site search reports constraints and a
digest under `scan_assumptions.placement`. Chain results use `placement`.
Missing required evidence is counted separately from hard rejections.

For `compare_builds`, supply enabled repeater IDs as usual. Placement uses their
actual coordinates. For example, `{"kit_budget":2,"placement":{"cost_per_site":60,"budget":100}}`
allows each single installation and excludes the pair. Both `kit_budget` and
`placement.kits` apply. A host layer must contain an exact point match for
each admitted site. With `require_permission` true and no host layer, all
proposals need review. Neither excluded nor review sites return to the baseline.
Inspect `report.placement` for settings, eligible IDs, decisions and the
geometry and terrain receipt for that snapshot. `eligible_sites_match_hosts`
is true only when at least one site passed and all passing sites matched
declared host points. This applies to those IDs only. Check `report.exclusions`
for options left out. Load layers into the session before solving links and
coverage. Editing project overlays can invalidate the coverage binding.
The tool accepts layer IDs, never file paths. Re-run after source changes or if an
edit prevents validation of the final snapshot. Verify finalists independently.

For a target scan, pass a `target_points` object with `targets` containing node
names or IDs (requires `session_id`), or point objects with `lat`, `lon`, and an
optional `label`. Choose `direction` (`downlink`, `uplink`, or `two_way`),
`scoring` (`balanced`, `minimum`, `mean`, or `usable_sum`), and optionally
`min_fade_margin_db`. The result includes individual path margins and the
fraction of targets reached. Two-way uses the weaker direction. Target scans
cannot weight population or exclude ground served by a prior coverage run.

A scan is refused before downloading if its candidate grid exceeds 400,000
cells. A Target Points scan also has a 400,000 direction-path limit. The
preflight multiplies the candidate count by the target count and counts two
directions for `two_way`. Narrow the area, raise `resolution_m`, or select
fewer targets to fit the limits. The coverage thresholds must decrease from
good to fair to marginal.

Results carry `score`, per-band cell counts, `covered_fraction`, and a
`distinct_candidates` total. **Scores compare only within one scan**: they depend
on the thresholds and weights used and are not an absolute quality measure. The
same place reported in more than one streamed chunk is collapsed to one entry.

Every outcome includes an `assumptions` list. It states the spacing, range,
thresholds, transmitter placement, whether clutter was modelled, and whether
served ground was excluded. A ranking read without it is misleading.

#### Ranking by coverage added

By default a scan ranks candidates by the coverage they produce in total. On a
network that already serves a town, the winner is then a hill over that town -
true, and useless for deciding where to extend.

`exclude_coverage_from` takes a `coverage_id` from an earlier `start_coverage` run
and discounts ground that run already serves, so candidates rank by what they would
*add*. `already_served_at` decides how well-served counts as served, and its cutoff
comes from the band thresholds of the run that produced the cells - so "fair or
better" means what it meant when the coverage was computed, not what the scan would
have meant by it.

`transmitter_system_id` and `receiver_system_id` copy fully resolved saved
systems under the session lock. The IDs select the candidate and reference
radio profiles respectively. Area scans and downlink target scans have the
candidate transmit. In uplink target scans the candidate receives. Two-way
target scans use both roles. Radio node targets use their own profiles, while
map points and markers use the reference profile. Geographic azimuths and
tilt remain fixed. Omitting both preserves
the historical 10 m TX, 2 m RX, 33 dBm EIRP, 5 dBi receive gain, 2 dB receive
loss, −100 dBm operating threshold, 6 dB noise figure, and 125 kHz bandwidth.
Noise factoring adds the existing environmental penalty to the selected RX
threshold; it does not add another gate. `scan_assumptions` records immutable
versioned inputs and the actual backend. Each candidate includes its evaluated
origin and unavailable sample count, separately from the hex-center coordinates.

With `session_id`, the scan also freezes that session's ambient-noise settings.
Environmental-noise factoring with the optional atmospheric component evaluates
each actual receiver location on CPU; compatible measurements keep precedence.
Unavailable requested atmospheric inputs, including unsupported frequencies,
produce unknown sample counts. A scan without a session uses legacy noise defaults.

The response reports `excluded_served_cells` so a caller can confirm the exclusion
actually took effect before waiting for the scan. `already_served_at` without
`exclude_coverage_from` is an error rather than a silent no-op.

### Repeater chains

`start_repeater_chain` proposes relay sites connecting two places that cannot
reach each other directly.

| Argument | Default | Notes |
| --- | --- | --- |
| `from`, `to` | required | Endpoint form as for `evaluate_link` |
| `session_id` | — | Supplies frequency, thresholds and named nodes |
| `max_hop_m` | 10 000 | 500–50 000. Shorter hops are more robust and widen the search |
| `minimum_margin_db` | 0 | −20 to 40, required in both directions |
| `exclude_land_cover` | — | Class labels or NLCD codes to keep relays off |
| `allow_land_cover` | — | Replaces the default set entirely |
| `relay_system_id` | standard omnidirectional repeater | A built-in system ID or a system in the specified session. Uses the selected equipment, mounting height and fixed antenna bearing at each new site. |
| `relay_antenna_height_m` | selected installation height (6 m by default) | 0–1000. Uses the installation's height reference. |
| `frequency_mhz` | session's, else 910.525 | |
| `candidate_source` | `corridor` | `corridor` or `supplied` |
| `candidate_sites` | — | Explicit `{id,lat,lon,provenance?}` sites, combined with candidate nodes in supplied mode; at most 32 total |
| `candidate_nodes` | — | Session node/marker references; copies IDs and coordinates, requires `session_id` |
| `exclusion_polygons` | — | `{id,vertices:[[latitude,longitude],...]}`; at most 32 polygons, 256 vertices each |

By default, water, permanent ice, and wetlands are excluded, matching the
application. Supplying `allow_land_cover` replaces this default set entirely with
the explicit allow-list. Give `exclude_land_cover` or `allow_land_cover`, not
both. Classes are accepted as labels (`Evergreen Forest`) or codes.

A route needing more than 40 hops is refused with the arithmetic, since each hop
costs a terrain profile in a widening search.

Supplied mode searches a bounded general graph, so a valid detour may leave
the generated corridor or visit candidates in a different order. Candidate IDs
and provided provenance appear with relays. Explicit exclusions apply to
intermediate placements, including their boundaries. Missing land cover never
becomes an allowed site. A direct qualifying endpoint hop returns an error stating
that no repeater is needed.

The result lists relays in order with each hop's margin, the route length against
the straight-line distance, and the `limiting_margin_db` of the weakest hop. If
the endpoints already have a qualifying direct hop within `max_hop_m`, the search
returns an error stating that no repeater is needed. Proposed positions are
ground that works for RF; they carry no information about land ownership,
access, or permission to build, which the assumptions state.

## Export

| Tool | Arguments | Result |
| --- | --- | --- |
| `export_gis` | `session_id`, `output_dir`, `base_filename`, format flags, `coverage_id?`, `only_nodes?`, `include_vector_layers?`, `overwrite?` | Paths and sizes written |
| `export_coverage` | `coverage_id`, `output_dir`, `base_filename`, `png?`, `jpeg?`, `kmz?`, `html?`, `geojson?`, `geotiff?`, `geotiff_mode?`, `basemap?`, `opacity?`, `image_size?`, `title?`, `include_links?`, `overwrite?` | A coverage result as a map or GIS layer |
| `export_links_csv` | `session_id`, `path`, `overwrite?` | Row count |
| `export_site_candidates` | `source_path`, `destination`, `format`, `scope?`, `top_k?`, `selected?`, `overwrite?` | Cancellable job exporting a retained Site Finder JSON scan |
| `export_chirp_csv` | `session_id`, `path`, `overwrite?` | Repeater count. [CHIRP export](../how-to/coordinate-repeaters.md) is experimental |
| `export_geojson_link` | `session_id`, `include_links?`, `coverage_id?`, `only_nodes?`, `path?`, `overwrite?` | A geojson.io URL, or the file it was written to |
| `export_project_bundle` | `session_id`, `path`, `include_inventory_ids?`, `overwrite?` | Written path |

A geojson.io link carries the whole map inside the URL, up to 64 KiB, and
coarsens coverage to fit. Building it uploads nothing; opening it shows node names
and positions to geojson.io. Give `path` to keep a long URL out of the reply.

A project bundle holds the network, its vector layers and local rasters, and the
modelling assumptions in force. It leaves out stored links and, unless
`include_inventory_ids` is set, inventory IDs. Site Finder assumptions come from
the saved preference file, or its defaults.

With `include_vector_layers`, enabled vector layers are written into the KML or
KMZ, and as `{stem}_layers.geojson` beside the GeoJSON.

`export_site_candidates` accepts `format: "csv"` or `"geojson"` and
`scope: "full"` (default), `"top_k"`, or `"selected"`. Selected scope uses
up to 10,000 `[latitude,longitude]` hex centers from the saved scan. Rankings
include refinement tiers and remain original ranks when exporting a subset.
Both formats include raw/adjusted scores, counts including unavailable samples,
per-result resolution, center and evaluated-origin coordinates, and original
provenance. Legacy unknown origins are explicitly marked; GeoJSON geometry
uses longitude then latitude. Provenance is stored once per output (the first
CSV row or the GeoJSON FeatureCollection) and referenced by its SHA-256 ID.
Parsing is bounded to 64 MiB and 500,000 candidates. Atomic publication keeps
an existing destination intact on failure or cancellation; use `cancel_job`
on its returned handle to stop it.

Formats: `kml`, `kmz`, `geojson`, `geotiff`. Naming any format replaces the
GeoJSON default rather than adding to it, so asking for KML alone does not also
write GeoJSON.

Filenames are derived from `base_filename`, and are not simply the stem plus an
extension:

| Format | Written as |
| --- | --- |
| KML | `{stem}.kml` |
| KMZ | `{stem}.kmz` |
| GeoJSON | `{stem}_coverage.geojson` and `{stem}_network.geojson` |
| GeoTIFF | `{stem}_coverage.tif` and a `{stem}_coverage.tfw` world file |

`base_filename` must be a filename rather than a path: a separator or `..` is
refused, since it would write outside `output_dir`.

A GeoTIFF is a coverage raster, so it needs `coverage_id` and is refused without
one rather than writing an empty file. `geotiff_mode` selects what each pixel
stores: `colors` (default, the map's own categories) or `snr_db` (fade margin
as 32-bit floats). Requests for `rx_power_dbm` return an unavailable-mode error.

Written paths are reported as they resolved, not as they were given: a relative
path, or a POSIX-style one passed to a Windows build, lands somewhere the caller
may not expect, and echoing back its own input would leave the file unfindable.

Existing files are never replaced unless `overwrite` is set. The check asks the
writers which paths they will produce rather than guessing, so it covers the
suffixed names above.

A network with no calculated links exports its nodes and says so in `notes`; run
`solve_links` first if the links were wanted.

`export_coverage` writes a retained coverage result on its own, needing only a
`coverage_id`. Use it when the question is "give me that coverage map";
`export_gis` is for when the network's nodes and links are wanted alongside it.
Both write the coverage to the same filenames, from one shared declaration, so
they cannot disagree about where it lands.

Cells with no prediction are reported in `notes`: they are holes in the raster
rather than ground known to be uncovered, and a reader of the file cannot tell the
difference.

### Coverage maps

Pass one node or several in `start_coverage`'s `nodes` list, or omit the list to
use all enabled radios. Pass the returned `coverage_id` to `export_coverage`.
New results and coverage archives keep the names and positions captured during
the calculation, so markers survive later edits, closing the source session,
and restarting the server. Include solved links by keeping the source network
open and unchanged.

| Flag | File | Contents |
| --- | --- | --- |
| `png`, `jpeg` | `{stem}_coverage_map.png` / `.jpg` | Title, basemap, coverage, site names, legend, scale bar and credit |
| `kmz` | `{stem}_coverage_map.kmz` | Google Earth overlay, site placemarks and legend |
| `html` | `{stem}_coverage_map.html` | Interactive page with opacity control |

`merge_mode: best_unit` colours multi-site coverage by serving site. With
`best_unit` or `redundancy`, `html` and `kmz` also carry up to 64 switchable site
layers by default. Use `site_layers: ["North Ridge", "7"]` for specific sites,
`site_layers: ["*"]` for every qualifying retained site layer, or
`site_layers: []` for the combined layer alone. Individual layers show signal
strength. They require retained site margins. Large layer sets may be rendered
at a lower image resolution while the combined map keeps its own size.
`basemap` is `road`
(default), `topographic`, `satellite` or `none`.
`opacity` is 0.1 to 1 (default 0.6) and `image_size` is the longest side, 512 to
8192 pixels (default 2400). The web page caps the longest side at 4096, and large
images may be scaled down to fit the pixel budget. `include_links` draws solved
links between the coverage sites.

Picture basemap tiles come from the selected provider. HTML uses OpenFreeMap
streets when opened, regardless of the picture provider selected. The provider
learns the area shown. Exports made offline or with `basemap: none` use a plain
background for both pictures and the web page. Coverage spanning the
antimeridian is unsupported. PNG, JPEG and HTML use Web Mercator, which supports
latitudes up to about 85° north or south.

This web page is simpler than the desktop's Interactive Map: it has no link
profiles.

**Not available headless:**

- Site Finder images and animated Height Study GIFs.
- The desktop's HTML exports (Interactive Map, Coverage Report and Height Study
  web page) and Packet Delivery results. These are built from desktop application
  state.

Use the desktop application for those.

## Amateur licenses

RidgeCast keeps a local SQLite copy of the FCC ULS amateur catalogue, so "who is
licensed near here" is answerable offline once it is imported.

| Tool | Arguments | Result |
| --- | --- | --- |
| `amateur_catalogue_status` | — | Counts, source date, import date |
| `amateur_licenses_in_bounds` | area, `include_inactive?`, `limit?` | Licenses in the area |
| `amateur_find_callsign` | `callsign` | One license, or not found |
| `refresh_amateur_catalogue` | — | Job handle; downloads and imports |

`limit` defaults to 100 and is capped at 500. The result reports `truncated` when
there are more, because a query over a wide area matches tens of thousands of rows
and a silently cut list reads as a complete one.

Inactive licenses - expired, cancelled, terminated - are excluded unless
`include_inactive` is set.

Two caveats the results carry, and which a caller should pass on:

- **A license address is where the licensee receives post, not where their antenna
  is.** For a club or a repeater trustee it is often a mailing address with no
  radio at it. Treat a license as evidence someone is nearby, not as a site.
- **Addresses without coordinates never appear in a bounds query.** Most of the
  catalogue is in this state, so an empty result is not proof that nobody is
  licensed there. `amateur_catalogue_status` reports how many are affected.

`location_quality` distinguishes an exact address match from a looser one; a
non-exact match can be some distance from the real address.

The catalogue is not shipped. `refresh_amateur_catalogue` downloads hundreds of
megabytes and imports it, so it is a job, and it is refused when the server is
running offline.

## Settings

Every prediction rests on these. Most individual link or point replies do not
carry the full settings snapshot, so compare runs made under consistent
settings - whereas `.rccov` archives, `start_site_finder` (`scan_assumptions`),
analysis reports (`resolved_profile`), and long-running workers (`surface_status` /
provenance) record the settings that produced them.

| Tool | Arguments | Result |
| --- | --- | --- |
| `describe_settings` | — | Model, clutter, surfaces, offline state, cache root |
| `change_settings` | any of the fields below | What changed, and whether earlier results are invalidated |
| `configure_atmospheric_noise` | `session_id`, `enabled`, `month`, `utc_hour` | Enables/disables P.372 atmospheric noise (20–30 MHz) for the session; clears links |

| Field | Notes |
| --- | --- |
| `propagation_model` | `itm` (default), `p1812` (existing inspired approximation), or `itu_r_p1812_7_outdoor` (validated complete outdoor CPU method). GPU applies only to supported ITM settings. |
| `itm` | Complete explicit ITM ground, climate, polarization and confidence/reliability object; omission preserves current inputs. |
| `p1812_complete` | Complete versioned environment object: explicit DN/N0/zone, time/location percentages, polarization, resolution and optional coast distances. Missing required inputs prevent complete-model selection. See [scientific inputs](scientific-models.md). |
| `p1812_time_percent` | Input accepts 1–99 for compatibility, but the active approximation normalizes it to 50. It does not calculate time variability. |
| `measured_surfaces_enabled` | Use LiDAR surfaces instead of categorical clutter heights |
| `land_cover_clutter_enabled` | Off makes every prediction optimistic |
| `clutter_heights_m` | `[[class_code, height_m], …]` overrides |
| `offline` | Stop or resume downloads. Resuming is refused, and nothing in the change is applied, when the server was started with `--offline` |

These configure process-wide defaults captured by subsequently started jobs.
Already running jobs retain their immutable settings snapshot; `invalidates_results`
reports that older results should be compared using their recorded assumptions.

`describe_settings` reports clutter heights for the classes where they matter most -
forest and developed land - rather than all twenty.

## Systems and imports

| Tool | Arguments | Result |
| --- | --- | --- |
| `upsert_system` | `session_id`, `id`, any radio fields | Created or replaced, with the nodes affected |
| `remove_system` | `session_id`, `id` | Removed |
| `import_radio_mobile` | `session_id`, `path`, `groups?` | Counts and collisions |
| `import_site_list` | `session_id`, `path`, `groups?` | Added, updated and unchanged counts |
| `import_node_sources` | `template_session_id?`, `sources?`, filters, role systems, `force_fetch?`, `frequency_mhz?`, `groups?` | A new unsaved session, and the import log |
| `import_vector_layer` | `session_id`, `path`, `embed?` | The layer added |
| `import_antenna_pattern` | `session_id`, `path`, `node?` or `system?` | What received the pattern; links are cleared |
| `import_legacy_terrain` | `path` | The SRTM tile copied into the terrain cache |
| `open_project_bundle` | `path`, `destination_dir`, `adopt_assumptions?` | A new session, and the bundle's assumptions |

A system profile is the radio settings nodes inherit. Reusing an `id` edits that
profile and keeps whatever the call does not name, so a partial edit does not
silently reset the rest of the radio. Editing one changes every node inheriting
from it: `describe_network` reports `used_by_node_count` per profile, which is the
blast radius.

`remove_system` is refused while nodes still use the profile, naming them. Removing
it would make those nodes fall back to defaults, changing every prediction for them
with nothing in the output to show why.

`import_radio_mobile` takes the path prefix without an extension; the importer
reads the matching files beside it. It changes memory only.

`groups` names node groups for the imported nodes. A name matching an existing
group reuses it, and any other creates a group. It works on `merge_network` too.

`import_site_list` reads `name,latitude,longitude` rows and skips rows without a
usable position. Importing a name again updates that node.

`import_node_sources` fetches from the sources in the workspace's
`node_sources.json`, or the built-in defaults; a client cannot supply a URL. As in
the desktop app, the result is a network of the imported nodes alone, so it opens
as a new session and takes only systems, groups and frequency from
`template_session_id`. Filters are `regions` (with `keep_regionless`), `area`, or
`near_lat`, `near_lon` and `radius_km`; with none, every node is kept. Repeaters
are imported by default, while rooms, companions and sensors are skipped unless
`room_system`, `companion_system` or `sensor_system` is given (an empty string
selects the default radio). A cached reply is reused whatever its age unless
`force_fetch` is set.

`import_vector_layer` references the source file unless `embed` is true. A bundle
or an embedded layer is what travels to another machine.

`import_legacy_terrain` takes a tile named for its south-west corner, such as
`N47W123.BIL`. It writes to the cache the desktop app also uses.

`open_project_bundle` extracts into a directory that must not exist yet. The
bundle's assumptions are reported but not used unless `adopt_assumptions` is
true. Adopting applies propagation, clutter and terrain model inputs to every
session in this server process without saving preferences; download mirrors and
Site Finder settings are never taken from the bundle.

## Weak spots in a service area

| Tool | Arguments | Result |
| --- | --- | --- |
| `find_coverage_gaps` | `session_id`, `coverage_id`, rectangular area or `area_layer_id`, `threshold_db?` | Ranked gaps for rectangles or a job for polygon totals |

"How much do we cover" is a total and "where should we put a node" is a
recommendation. This is neither: it locates and ranks the problems, which is what
someone asks when they have a service area in mind - a town, a ZIP code, a valley -
and want to know what is wrong with their network now.

Each gap reports its extent, area, cell count, the population living in it, the
best and worst margin inside it, and the nearest existing node, which is usually
where a fix starts. Contiguous weak cells are clustered, so two weak patches
separated by served ground are reported as the two problems they are.

`threshold_db` decides what counts as served, defaulting to the network's own
"fair" band - the level its coverage map already calls usable.

**Ground the coverage never evaluated is not a gap.** An area reaching beyond the
coverage extent sets `area_partly_unevaluated` and says so in `notes`: the part
outside is unknown, and reporting it as a hole would invent a problem or hide a
real one behind a thorough-looking number. Cells whose terrain was unavailable are
counted separately again, as `no_data_cells`.

For a rectangle, the tool still selects cells by centre. For an irregular
boundary, set `area_layer_id` to the imported vector overlay's `id` in the
session network. Omit `bounds`, `centre_lat`, `centre_lon` and `radius_m`.
Use a loaded or embedded polygon layer and current two-way coverage for all
enabled radios. Historical results without a service receipt require a new
solve. Poll `job_status` or use `cancel_job`. The polygon job returns a
summary without ranked clusters. Compare `threshold_db_requested` with
`area.service_study.minimum_margin_db_tenths` for rounding to 0.1 dB.

Read `area.totals` for the union and its served, unserved, missing and
outside-domain km². Service is local two-way RF through the same contributor.
Population assumes uniform density within each partially clipped cell.
Facility points on exterior edges count and points on hole edges are excluded.
The [polygon limits and area method](network-analysis.md#polygon-service-area)
apply, including ±85° latitude, 10° wrapped longitude span, 1,024 polygon
points and 2 million candidate intersections. An overlay can contain up to
100,000 features including lines and points. Remove unrelated features or
split the layer to reduce this count. A coarser grid reduces intersections only.

## Finding nodes

| Tool | Arguments | Result |
| --- | --- | --- |
| `find_nodes` | `session_id`, `name_contains?`, `area?`, `limit?` | Matching nodes |

Use this rather than `describe_network` when looking for particular nodes. A
70-node network is 41 KB of JSON and a larger one is far more; reading all of it
to find one node wastes the context needed for the actual work. Reports `matched`
against `returned` so a truncated list is never mistaken for a complete one.

## Meta

| Tool | Arguments | Result |
| --- | --- | --- |
| `server_capabilities` | — | Version, cache root, workspace folder and the workspace files loaded, offline state and whether the operator locked it, GPU availability, propagation model, and current supported and unsupported lists |
| `report_limitation` | `kind`, `summary`, `request`, `attempted`, `missing`, `suggestion?` | Path written and total entries |

`kind` is one of:

| Kind | Meaning |
| --- | --- |
| `missing_capability` | RidgeCast cannot do this at all |
| `not_exposed` | RidgeCast can, but no tool reaches it |
| `missing_data` | Terrain, population or place data was unavailable |
| `suspect_result` | An answer that looks wrong |
| `awkward_interface` | Possible, but needlessly hard |
| `too_slow` | Worked, but unusably slow |

Entries append to a Markdown file, newest last, one `##` heading each with
labelled lines. An entry missing `summary`, `request`, `attempted` or `missing` is
refused: an entry that cannot be triaged is worse than none. Multi-line pasted
output is flattened so one entry cannot break the file's structure.

Entries are written by a model and read later by people and other agents, so
the text is made inert before it is written: angle brackets are escaped, so
nothing can hide in an HTML comment that a rendered view would not show; image
syntax is broken, so viewing the file fetches nothing; and each field is cut at
2000 characters, with a marker.

## Durable retained coverage

`save_coverage_artifact` accepts `coverage_id`, an explicit `.rccov` `path`, and
optional `overwrite: true`. It starts a cancelable job and publishes a complete
versioned archive atomically. It preserves numeric cells, original per-node
margins, raw directional margins/unknown directions, thresholds, grid settings,
receiver assumptions, propagation/terrain/clutter inputs and network identity.

`load_coverage_artifact` accepts `path`, optional `session_id` and optional
`expected_coverage_id`. With a session, RidgeCast compares the file against
the project's saved Coverage workspace. For an ad hoc run, supply both
`session_id` and `expected_coverage_id`. Use the retained `coverage_id` of
a completed two-way `start_coverage` calculation from that session. The
server checks the reference against live radio and model inputs, source data
and the ordered grid. Another loaded archive cannot serve as the reference.
Without an independent request, the result stays historical.

Poll `job_status` for the fresh `coverage_id`. Normal retention and eviction budgets
apply. Loading validates the header/version, expanded/compressed bounds,
checksum, geometry and margin indices. Limits are 256 MiB compressed, 1 GiB
expanded, 2,000,000 cells and 4,096 radios. Canceling a load before publication
adds no retained result. Canceling a staged save preserves the previous file.

Read `attachment` in the completed job result before using its handle. Use
`radius_m` for the effective cell radius, `requested_radius_m` for the original
request, `contributors` for the ordered radio IDs and `unavailable_paths`
for the count of unavailable directions when recorded.

- `current` requires a matching session, resolved radios, radio IDs, RF model,
  registered data and measured surfaces. The server verifies the ordered
  contributors, two-way completion receipt, cutoff and effective grid.
  Analysis rechecks the binding. A later radio or cutoff edit can invalidate
  the result. Changing opacity, blur or blend mode preserves it.
- `historical` includes a `reason`. Omitting `session_id`, different inputs,
  older files without complete evidence, synthetic places and incomplete
  contributor sets give an export-only handle. To check a different session,
  load the file again. A historical image or GIS export remains available.
- A malformed or oversized archive fails the job without creating a handle.

Desktop **Coverage → Results** also [opens these files](files-and-formats.md#portable-coverage).
Treat them as sensitive. A checksum detects corruption but cannot verify
who supplied the calculation.

## Offline task jobs

`start_offline_task` accepts an explicit `requirements` object and optional
`prepare_online` (default `false`). Inspect-only mode reads source caches on a
worker without provider requests. Preparation visits selected bounded requirements,
then rechecks sampled source data. Poll and cancel it through the usual job tools.

Example terrain/clutter check for one link:

```json
{
  "requirements": {
    "geometry": {
      "task": "links",
      "pairs": [[{"lat":47.6,"lon":-122.3},{"lat":47.61,"lon":-122.31}]],
      "spacing_m": 50
    },
    "land_cover": true,
    "population": false,
    "ambient_noise": false,
    "measured_surfaces": false,
    "max_probes": 10000
  },
  "prepare_online": false
}
```

Other geometry variants use `task: "coverage"` with `centers`, `range_m` and
`resolution_m`, or `task: "site_finder"` with WGS84 `bounds` (`west`, `south`,
`east`, `north`), `range_m`, `resolution_m` and `refinement`. For Target Points
scans, supply `targets` as an array of `{lat, lon}` objects so the check includes
direct paths to those locations. If the scan uses a sampling mode other than
Highest, set `target_sampling` to `HexCenter`, `HexAverage`, or
`HexHighestLandCover` to match. Measured obstruction surfaces apply to link
and coverage tasks. Optional
`basemap_zooms: [min,max]` checks exact tiles over the task rectangle for
`basemap_source` (Road by default, Topographic, Satellite, or None). The check
covers up to 512 tiles. Online preparation can fill a Topographic request of up
to 16 tiles. Road and Satellite check existing cached images. Site Finder
requests can set `site_water_classification: true` to verify or prepare up to
256 regional water tiles across the search footprint. MCP Site Finder reads
prepared detailed water from disk and uses categorical land cover where
detailed water is unavailable. Both tile rows are
optional for the RF readiness summary. Reports expose ready/missing/partial/unsupported/capped
states, valid probes, file inventory and rough download estimates separately from
calculation-cache reuse. See [offline tasks](../how-to/work-offline-and-manage-caches.md).

## Worker concurrency

Each RF job captures immutable propagation, radio and applicable source/noise
settings before execution. Later settings changes affect new jobs; captured jobs
can finish under their original model and report its provenance. At most four
worker jobs execute concurrently. Requests beyond that cap fail explicitly;
wait for a job to finish before starting another.

Retained coverage also checks model/source settings at completion. If those
settings change while calculation is running, the obsolete result is rejected;
start a new coverage job with the current settings.

Each session has its own lock, so work on one network does not block another. A
coverage run copies the network under that lock and then releases it, so a run
taking minutes does not block other requests against the same session - but it
also means edits made mid-run do not affect it.
Blocking engine work runs on plain threads outside the async runtime, because the
engine reaches the network through a blocking HTTP client that cannot run inside
one.

## Security model and file formats

### Path containment in detail

Every tool that takes a path validates it first (`crates/ridgecast-mcp/src/paths.rs`),
before any file is touched:

1. **Pattern rejection.** UNC and device paths (`\\host`, `\\?\`, `\\.\`,
   `/dev`, `/proc`) and Windows reserved device names are refused outright.
2. **Extension allowlist** for the tool (see above). The check is on the text
   given, before any resolution.
3. **Canonical resolution.** A path that is read is resolved to its real
   location (following symlinks and junctions), must exist, and must be a file.
   A path that is written has its *parent folder* resolved, and if the
   destination already exists (including as a symlink) its resolved target is
   checked too, so a link inside an allowed folder cannot point a write outside
   it. A destination that is an existing directory is refused.
4. **Containment.** The resolved path must lie inside at least one allowed
   directory, by path component. On Windows the comparison ignores case and treats
   a `\\?\` drive prefix as equal to the plain drive letter.
5. **Output directories** (`output_dir`) are checked the same way. If the
   directory does not exist yet, its deepest existing ancestor must be inside an
   allowed folder, and the part still to be created may not contain `..`.

Allowed folders are canonicalised once at startup; a folder that cannot be
resolved, or is not a directory, stops the server from starting. The paths the
server *returns* are the resolved ones.

**What the allowlist does not cover.** `--cache-dir` is trusted launch
configuration, not a tool argument, and is not checked against `--allow-dir`. The
`--limitation-log` path is likewise a launch option: `report_limitation` appends
to it even when it lies outside every allowed folder, and creates missing parent
directories. Point it at a folder you are content for the client to append to.

### Limitation log format

`report_limitation` appends to the file named by `--limitation-log` (default
`docs/review/mcp-limitations.md`, relative to the server's working directory).
The file is created on first use with a fixed `# MCP limitation log` heading and
short preamble, and appends are serialized so concurrent reports cannot
interleave. Each entry is:

```markdown

## <summary, on one line>

- **Recorded:** <UTC timestamp>
- **Kind:** <label> (`<kind slug>`)
- **Reported by:** <client>            (only if given)
- **Request:** <what the person asked for>
- **Attempted:** <what was tried>
- **Missing:** <what was missing>
- **Suggestion:** <idea>               (only if given)
```

`summary`, `request`, `attempted` and `missing` must be non-blank or the report
is refused. Every field is flattened to a single line (runs of whitespace,
including newlines, become one space, and a blank value is written as
`(not given)`), so pasted tool output cannot add a `##` heading or break the
structure. The returned `total_entries` is the number of lines in the file that
start with `## `. Entries are never edited or removed by the server.

### Analysis input precedence

`analyze_network` resolves each option from three layers; the first that supplies a
value wins:

1. **Explicit arguments on the call.** Anything you pass (`minimum_margin_db`,
   `route_goal`, `phy_rate_bps`, `latency_ms_per_hop` or `latency_unknown`,
   `independence_mode`, `service_direction`, `exact_contention`,
   `sweep_articulation_only`) is an override. Overrides win even when the value
   is zero or "unknown": `latency_unknown: true` forces latency to unset even if
   the saved profile has one.
2. **The saved analysis profile** stored in the session (see *Authored analysis
   inputs*), for options you did not pass.
3. **The request's built-in defaults**: margin 0 dB, fewest hops, node-disjoint
   routes, two-way service, no rate or latency, no exact contention, no
   articulation-only sweep.

A profile value replaces a built-in default only when the request still holds
that default, so a call cannot request "margin 0" explicitly without also
passing it as an argument. The flag options (`exact_contention`,
`sweep_articulation_only`) are on if either the profile or the call turns them
on, unless the call passes them explicitly. `risk_pool_cap` defaults to 64 and
must be 1 to 128; `ignore_endpoint_risk` defaults to true. The resolved profile
that was actually used is reported back with the result.

### The `.rccov` coverage archive

`save_coverage_artifact` and `load_coverage_artifact` use a versioned binary
container. The desktop application's per-node `.rcov` cache grids use
machine-local `RCCOV002` (see
[Coverage maps](../concepts/coverage.md#run-internals-and-cache-identity-for-maintainers)).

| Offset | Content |
| --- | --- |
| 0–7 | magic `RCCOV001` |
| 8–15 | uncompressed payload length, u64 little-endian |
| 16–47 | SHA-256 of the uncompressed payload |
| 48– | the payload as one zstd stream (level 3) |

The payload is JSON (`version` 1) holding the session id, the cells (polygon of
at most 64 vertices, RGBA colour, signal in dB or null for non-finite values,
an offline-unavailable flag, and for Best Unit, Redundancy and Unique Coverage
the per-node summaries and margins), the grid resolution and range, the three
fade-margin thresholds, the merge mode, node ids, the creation time, bounds, and
a **provenance** record: SHA-256 of the authored network (sorted nodes, systems,
frequency and configuration, excluding solved links and allocator state, so
node ids are part of the identity), SHA-256 of the propagation, terrain and
clutter settings (download behaviour and cache sizing excluded, so going offline
does not invalidate a result), the source extent and a fingerprint of the cached
terrain and land-cover files under it, the transmitters, receiver, direction,
angular resolution and application version. The optional `domain_sha256_v1`
extension binds the ordered grid, identifiers, policy and completion receipt.
It also covers `rf_network_v1`, a separate fingerprint of frequency, ambient
noise and resolved enabled radios. Old readers can skip these extensions
and still read the original network fingerprint. Missing or inconsistent
evidence limits an MCP load to historical use even after re-export.

Limits are 256 MiB on disk, 1 GiB expanded, 2,000,000 cells and 4,096 nodes per cell.
Every sequence is read with a bound so a hostile file cannot make the reader
allocate past it. A load checks, in order, the file size, magic, length,
checksum, payload version, counts, finite positive dimensions and thresholds,
bounds, and cell geometry; any failure is an error, never a panic. A save
refuses to overwrite unless asked, refuses a result without provenance, and
publishes through a staged file so a failed or canceled save keeps the previous
destination.

**Binding to a session** (`validate_binding`) is a separate step that runs when
a loaded or retained result is used for analysis. It fails, with a message
telling you to recalculate, if the network fingerprint differs, if per-node
margins name nodes no longer in the session, if the cached source data under the
extent changed, if the coverage used synthetic place transmitters and per-node
margins are needed, or if the model settings differ. A result with no
provenance (a legacy one) can still be exported on its own but cannot be bound.

## Related pages

- [Drive RidgeCast from an AI assistant](../how-to/drive-ridgecast-from-an-ai-assistant.md)
- [Model limitations](model-limitations.md)
- [Propagation settings](propagation-settings.md)
- [Files and interchange formats](files-and-formats.md)
- [Data sources and caches](data-sources-and-caches.md)
