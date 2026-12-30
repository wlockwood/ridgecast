---
name: ridgecast
description: Plan radio and mesh networks against real terrain using the RidgeCast MCP server - find sites for a node, check whether two places can communicate, work out what signal an address would get, propose repeater chains, and edit or save network files. Use when asked where to put a radio, whether a link will work, how to extend a mesh network, how much coverage somewhere gets, or anything involving RF propagation, terrain profiles, fade margin, Fresnel clearance, or a .net/.json/.yaml RidgeCast network. Also covers recording gaps where RidgeCast cannot answer a question.
---

# Planning radio networks with RidgeCast

RidgeCast predicts how radio signals travel over real terrain. This skill drives it
through the `ridgecast` MCP server.

Two things make this domain unforgiving, and most of this document follows from them:

- **Every answer rests on assumptions the person cares about.** A 2 m handheld and a
  20 m mast on the same hill give completely different answers. If you substitute a
  default for something they meant to specify, your answer is confidently wrong.
- **A plausible number is indistinguishable from a correct one.** Coordinates in the
  wrong place, an unresolved address guessed at, or clutter switched off all produce
  output that looks perfectly reasonable. Nothing downstream reveals the error.

## Start here

Call `server_capabilities` first, once, before planning any multi-step task. It lists
what this server can and cannot do, so you do not build a plan around a tool that
does not exist.

**Never assume a network file is loaded.** Nothing is opened automatically. Either the
person names a file and you `open_network` it, or you `create_network`. If a request
refers to "the network" or "our mesh" without naming a file, ask which file.

## Locations are your responsibility

**Turning a place name into coordinates is your job, not RidgeCast's.** The server
geocodes US street addresses and nothing else, by design. Resolve place names
such as "the Fred Meyer in Ballard", "downtown Seattle", or "Discovery Park"
using a map or another source you can cite.

So:

- **A street address:** try `resolve_place` first. The US Census locator is
  authoritative for street addresses and more reliable than your own recollection
  of a specific one.
- **Anything else** — a city, a business, a park, a landmark: resolve it yourself.
  Do not call `resolve_place` and report failure; that is the expected answer and
  tells the person nothing.

Then, every time:

1. **Say where the coordinates came from.** For the Ballard Fred Meyer, give
   the coordinates you used and cite the source for the mapped location at
   915 NW 45th St in Seattle.
2. **Have them confirm before anything long.** A site scan or coverage run is
   minutes of work. Confirming the location first costs one exchange and saves all
   of it.
3. **Never substitute a guess silently.** A plausible wrong coordinate is the worst
   failure mode here: every prediction downstream is confidently about the wrong
   place, and nothing in the output reveals it.

**Do not file a limitation for an unresolvable place name.** It is not a gap — it
is the documented division of responsibility, and logging it every time would bury
the findings that matter. The one exception is `resolve_place` returning a
`limitation` field, which it sets only when the geocoding *service* is unreachable.
Pass that one through.

### Sanity-check a coordinate before spending minutes on it

Latitude before longitude, and longitudes in the Americas are negative.
`query_point` is seconds and returns the elevation and land cover, which is usually
enough to catch a transposition or a wrong hemisphere before a long run. If the
elevation comes back as `fallback (no data)`, the location may be in the ocean.

## Choosing the right tool

| The question | The tool |
|---|---|
| What is the ground like here? | `query_point` |
| What is between these two points? | `terrain_profile` (terrain only — says nothing about whether a radio works) |
| Will these two sites reach each other? | `evaluate_link` |
| What signal would someone get at this address? | `signal_at_point` |
| How high does the antenna have to be? | `solve_antenna_height` |
| Where should we put a node? | `start_site_finder` |
| How do we connect two places that cannot see each other? | `start_repeater_chain` |
| How much area or population does this cover? | `start_coverage` |
| Where are our weak spots in area X? | `start_coverage`, then `find_coverage_gaps` |
| Can I have a map of what we *don't* cover? | `export_coverage_gaps` |
| Where can this node be heard? | `start_coverage` with `direction: "tx"` |
| Where can this node hear? | `start_coverage` with `direction: "rx"` |
| Which nodes are called X, or sit in area Y? | `find_nodes` |
| How many links, and how strong? | `describe_links` |
| What is our most connected node? | `describe_links` |
| Which links are closest to failing? | `describe_links`, then `most_marginal` |
| Which sites are single points of failure? | `analyze_network` with `critical_nodes` |
| Which *links* are single points of failure? | `analyze_network` with `critical_links` |
| What is the weakest hop between X and Y? | `analyze_network` with `best_route` |
| What breaks if any one site is lost? | `analyze_network` with `full_n_minus_one` |
| How fast is this route? | `analyze_network` with `throughput` and a `phy_rate_bps` |
| Can these two nodes reach each other through the mesh? | `solve_links`, then `analyze_network` |
| How long will a scan of this area take? | `terrain_readiness` first |
| Can I have this as a file to open elsewhere? | `export_gis`, or `export_links_csv` |
| Can you bring in this file of sites, routes or an antenna pattern? | `import_site_list`, `import_radio_mobile`, `import_vector_layer`, `import_antenna_pattern` |
| What nodes are already out there? | `import_node_sources` |
| Who is licensed near here? | `amateur_licenses_in_bounds` |
| Which candidate site links to us *and* serves the most people? | see [Scoring a place that is not a node yet](#scoring-a-place-that-is-not-a-node-yet) |
| What model produced this answer? | `describe_settings` |

For a single place, use `signal_at_point`: it considers the nearest 24 enabled
nodes and evaluates their paths when their configured ranges allow it. Report
the returned `evaluation_scope`; omitted or unavailable paths may still serve
the point. Use `start_coverage` when the question is genuinely
about area or population reached — it takes minutes, so do not reach for it to
answer a question about one address.

To find particular nodes, use `find_nodes` rather than `describe_network`. A large
network is tens of kilobytes of JSON, and reading all of it to find one node
wastes the context you need for the work itself.

For questions about the links themselves — how many, how strong, which are
marginal, which node is best connected — use `describe_links` rather than
`describe_network` with `include_links`. The latter dumps every link; the former
answers the question. Reach for the dump only when you genuinely need per-link
rows.

**Links do not exist until you solve them.** A network file holds nodes; which of
them can reach each other is computed. `analyze_network` refuses on an unsolved
network and tells you so. Run `solve_links` first, and warn the person it takes
minutes on a network of any size.

## Long operations

`solve_links`, `start_coverage`, `start_site_finder` and `start_repeater_chain`
return a `job_id` and run for minutes.

- Poll `job_status`. Do not call the tool again while a job is running.
- Terrain downloads happen first and are reported as a phase. A new area can be
  gigabytes, so call `terrain_readiness` beforehand and tell the person the cost
  rather than leaving them waiting in silence.
- Start coarse. `resolution_m: 200` or more for a first look; halving it roughly
  quadruples the work. Refine only the promising area.
- `cancel_job` if the person changes their mind or a scan is clearly too wide.

## Reporting a result

Always state the assumptions with the answer. Site scans and chain searches return an
`assumptions` list for exactly this purpose — relay it rather than dropping it.

Specifically, never report:

- a fade margin without saying what noise floor or sensitivity it is measured against
- a coverage verdict without the assumed antenna height
- a site ranking without saying whether clutter was modelled
- a "best" site without noting that scores compare only within one scan
- a covered area or population without the receiver it assumed
- a connectivity or route verdict without the minimum margin it used
- a failure ranking without saying whether it counted nodes or people
- a link count without separating two-way pairs from one-way ones: a link that
  closes one way only is not a usable link, however good it looks on a map
- a throughput figure without the PHY rate it assumed

Two more traps specific to the newer tools:

- **A coverage map can have holes that are not uncovered ground.** When
  `unavailable_cells` is non-zero, terrain was missing and downloads were off.
  Say so rather than reporting the area as if it were complete.
- **Solved antenna heights are an RF answer only.** They say nothing about
  whether a structure that tall can be built there, and neither do proposed relay
  sites.

Two facts are easy to lose and change the meaning of an answer:

- **A link needs to close in both directions.** `evaluate_link` reports `forward` and
  `reverse` separately and `link_closes_both_ways` for the verdict. A path that works
  downlink and fails uplink does not work.
- **Fresnel clearance below 0.6 means an obstructed path** even when the budget closes.
  Report it; a link that only works because of diffraction is fragile.

Proposed relay sites are ground that works for RF. They say nothing about who owns the
land, whether it can be reached, or whether anything may be built there. Say so.

## Coverage runs in two directions

`direction` on `start_coverage` chooses which way the signal travels, and these
names all mean the same two things:

- **`tx`** — forward coverage, transmit coverage, downlink. Where the nodes can be
  **heard**.
- **`rx`** — reverse coverage, receive coverage, uplink coverage. Where the nodes
  can **hear** a receiver talking back.

When someone says "reverse coverage" or "receive coverage", they mean
`direction: "rx"`. It is supported; do not report it as missing.

**A network is only usable where both hold.** The two differ whenever the ends
differ in power, gain or antenna height — which is nearly always, since a mast and
a handheld are not the same radio. On a real network one node's receive coverage
came out at nearly double its transmit coverage.

So: if someone asks about coverage without saying which direction, they almost
certainly mean both. Run each and report them separately. A transmit-only figure
overstates what a handheld user will actually experience, and nothing in the
number shows it.

## Assessing a service area

"Where are the weak spots in Ballard (ZIP code 98107)?" asks about the location
of gaps. Run `start_coverage` over the nodes serving the area in `best_unit`
mode, then pass its `coverage_id` and the area to `find_coverage_gaps`.

Three things to get right:

- **Resolve the boundary yourself.** A ZIP code, town or district is yours to turn
  into an extent, like any place name. Most are not rectangles, so a bounding box
  takes in ground outside them — say so when you report the result.
- **Make the coverage span the area.** If it does not, the report sets
  `area_partly_unevaluated`. Ground that was never evaluated is unknown, not
  uncovered, and you must not present a partial assessment as a complete one.
  Widen `range_m`, or the nodes included, and run it again.
- **Say what "served" meant.** The threshold defaults to the network's fair band.
  A stricter one finds more gaps; that is a change in the question, not in the
  network.

For a map rather than a list, `export_coverage_gaps` writes the gap cells as
GeoJSON — an inverted coverage layer, showing what is *not* served. The polygons
carry the same `gap_rank` as the report, so the two can be read together.

Each gap carries its nearest node, which is usually where a fix starts: raising
that node may be cheaper than adding one, so `solve_antenna_height` is often the
next call rather than `start_site_finder`.

## Scoring a place that is not a node yet

"Which of these locations would be the best site?" is a common question — often
about licensed operators' addresses, sometimes about a list of candidate hilltops.
It needs two different answers about each place, and only one of them has a tool
that takes a bare coordinate.

**Does it reach nearby network nodes?** `signal_at_point` checks a latitude and
longitude against at most the nearest 24 enabled nodes, without editing the
network. Nodes among those 24 can also be skipped by their configured range.
Serving entries report `limiting_fade_margin_db` and `closes_both_ways: true`;
paths that fail either direction appear in `rejected_nodes` with a reason.
Range skips and unavailable calculations also appear there, so rejection alone
does not mean a path was evaluated. The `evaluation_scope` counts eligible
enabled nodes with resolvable profiles, the nearest subset considered, paths
attempted and successfully evaluated, cap omissions, range skips, and unavailable
calculations. Report those counts with the verdict. A negative result rules out
only successfully evaluated paths; it gives no RF answer for capped, range-skipped,
or unavailable paths. Use
explicit `evaluate_link` calls for other plausible serving nodes before
rejecting a candidate as unable to reach the entire network.

The point query uses the shared test receiver by default: 1.5 m above ground,
22 dBm TX power, 0 dBi antenna gain, −100 dBm sensitivity, and 2 dB system loss.
Coordinate endpoints in `evaluate_link` and the receiver in `start_coverage`
use the same defaults. Set the available height, gain, and power overrides to
match the real equipment before comparing results.

**How many people would it serve?** `start_coverage` takes `points` as well as
`nodes`: a `points` entry is a name, a latitude, a longitude and optionally a
mast height, power and gain. Nothing is added to the network, so there is nothing
to undo and nothing a later save can bake in. Give the height the site would
actually have — a 6 m mast and a 2 m handheld are different sites — and mix
`points` with `nodes` freely in one run when you want a candidate compared
against what is already there.

A bare point uses the unassigned default node radio: 22 dBm TX power, 2 dBi
antenna gain, 6 m above ground, and 0 dB system loss. It does not select a named
system profile. Its receiving defaults are −100 dBm sensitivity, 125 kHz
bandwidth, and an inferred noise figure; the network supplies frequency and
noise-floor mode. Compare it with existing nodes only after matching the radio
assumptions. Override `antenna_height_m`, `tx_power_dbm`, and `antenna_gain_dbi`
when you know the real equipment, and state the assumptions in the result.

**Screening a long candidate list.** A coverage run per candidate takes about a
minute, so a list of a few hundred needs narrowing first — and the obvious
screens are wrong in a way that is easy to miss:

- **Elevation is a proxy for area, not for population.** Measured on a real
  network, the highest-ground candidate served 1121 people while a lower site in
  a populated valley served 6223. The candidate with the *largest* footprint,
  5.2 km², served 774 — a big circle drawn over empty forest. If the question is
  people, ranking by height answers a different one.
- **Distance from existing nodes is not it either**, since that selects for gaps
  rather than for population.

What actually screens for population is `start_site_finder` with population
grading: it scores an area for where coverage would reach the most people, and
the candidates worth coverage-testing are the ones sitting in its high-scoring
regions. Use it to narrow the field, then run coverage on the survivors to get
per-candidate figures.

If you screen some other way, **say which way and what it biases towards**. A
ranking is only as good as the shortlist it came from, and a screen chosen for
convenience will quietly decide the answer.

Three things to say when you report the ranking:

- A coverage run per candidate takes minutes each. Filter with `signal_at_point`
  first and only run coverage on the survivors; say how many you scored, because
  "the best of the five I tested" is a different claim from "the best there is".
- Ranking by population served is not the same as ranking by link quality. Report
  both figures per candidate and let the person weigh them, rather than collapsing
  them into one order and presenting it as the answer.
- **Say where the candidate list came from.** If it came from
  `amateur_licenses_in_bounds` and that result was truncated, the list is the
  alphabetically first N callsigns, which is not a sample of the area. See
  [Amateur license data](#amateur-license-data).

## Settings change what results mean

`describe_settings` reports the propagation model, whether clutter obstructs and
whether measured surfaces are used. Nothing in a result shows which settings
produced it, so **two results made under different settings are not comparable** —
if you change one mid-task, say so rather than presenting the new number beside the
old.

`change_settings` is process-wide. Before switching a model out from under results
the person has already seen, tell them. The response sets `invalidates_results` for
exactly this reason.

## Amateur license data

`amateur_licenses_in_bounds` answers "who is licensed near here" from a local copy
of the FCC catalogue. Useful for finding candidate operators and communities worth
covering.

Three things to say every time you report license results, because each makes an
answer wrong in a way the numbers do not show:

- A license address is **where post is received**, not where an antenna is. For a
  club or trustee it is often an address with no radio at it.
- **Most addresses in the catalogue have no coordinates**, and those never appear
  in a bounds query. An empty result is not proof nobody is licensed there. Call
  `amateur_catalogue_status` if you need to say how many are missing.
- **A truncated result is alphabetical, not representative.** The query returns
  licences ordered by callsign, so when `truncated` is true you have the first N
  callsigns in alphabetical order — nothing to do with distance, signal or
  suitability. Rank five candidates off such a list and you have ranked five
  A-prefixed callsigns. **Never build a comparison on a truncated result**: raise
  `limit`, or narrow the bounds until `truncated` is false, so you are choosing
  from all of them. If you cannot, say plainly that the candidates were the
  alphabetically first ones and that the real best site may not have been tested.

### Making sure the catalogue is there and current

The catalogue is a local import, not a live service, so it can be absent or
stale. Check before relying on it, especially for an area you have not worked in:

| Tool | What it tells you or does |
|---|---|
| `amateur_catalogue_status` | Whether a catalogue exists, how many licences and how many are active, how many addresses carry coordinates, and when it was imported. Instant and offline. |
| `refresh_amateur_catalogue` | Downloads the FCC archive and reimports it, replacing what is held. Hundreds of megabytes, so it returns a job handle. |

A bounds query against a missing catalogue fails and tells you to refresh. That
is the easy case. The harder case is a catalogue that exists but predates the
licences you care about, which looks like a correct empty answer — so when a
query over a populated area returns nobody, check `imported_utc` before
concluding anything.

Refreshing is a large download that replaces the existing data, so **ask before
starting one** unless the person has already asked for current data. Say how old
the current import is when you ask, and offer the alternative: the existing
catalogue is usually fine for planning, since licence addresses move slowly.

## Handing results over

An analysis that exists only in this conversation is hard to act on. `export_gis`
writes KML or KMZ for Google Earth, GeoJSON for web tools, and GeoTIFF for GIS;
`export_links_csv` writes the solved links for a spreadsheet.
`export_project_bundle` packages a network with its layers and assumptions for
another RidgeCast user, `export_chirp_csv` lists repeaters for radio programming,
and `export_geojson_link` makes a browser map (ask before sharing: the link shows
node names and positions to geojson.io).

For a map of a whole network, run `start_coverage` without `nodes` and with
`merge_mode: best_unit` (which site serves where) or `max_margin` (how strong),
then `export_coverage` with `png` to look at or share, `html` to explore, `kmz`
for Google Earth. Keep the session open so sites are named, and open the PNG to
check it before handing it over.

For a coverage map on its own, `export_coverage` needs only a `coverage_id`. Use
`export_gis` when the nodes and links are wanted alongside it; pass a
`coverage_id` there to include the coverage. GeoTIFF is a coverage raster and is
refused without one. Existing files are never replaced unless you ask, so offer
the person a new `base_filename` rather than reaching for `overwrite` when a name
collides.

GIF is not available here.

## Editing networks

Edits change memory only. Nothing reaches disk until `save_network` with an explicit
path, and replacing an existing file needs `overwrite: true`.

Do not save over the file someone gave you unless they ask for that. Prefer a new
path, and tell them where you wrote it.

Node edits that move a node or change its radio clear the calculated links, because
those were solved against a network that no longer exists. The edit result reports
this as `links_invalidated`.

## Recording what RidgeCast cannot do

`report_limitation` appends to the path configured with `--limitation-log`.
The default `docs/review/mcp-limitations.md` is relative to the server's working
directory; it is not necessarily a source checkout. For packaged use, configure
an absolute writable user-owned path. A write failure is reported by the tool;
do not claim the entry was saved in that case. These
entries are how gaps get fixed, so **file one every time you hit a wall** — not only
when asked.

File a report when:

- a capability is missing entirely (`missing_capability`)
- RidgeCast can do it but no tool reaches it (`not_exposed`) — `server_capabilities`
  lists these
- data was unavailable: no terrain, no population, no LiDAR for an area
  (`missing_data`) — but *not* a place name you were expected to resolve yourself
- a result looks wrong or implausible (`suspect_result`)
- it worked but the interface made it needlessly hard (`awkward_interface`)
- it worked but was too slow to be usable (`too_slow`)

Write the entry for a maintainer who was not in the conversation:

- `request` — what the person actually asked for, in their words
- `attempted` — which tools, with which arguments, and what came back
- `missing` — the specific thing that was absent, not "it didn't work"
- `suggestion` — only if you have a concrete view

A vague entry is refused, because a log full of vague entries is worse than none.

Filing a report does not discharge the obligation to tell the person. Say what you
could not do, and never offer a weaker answer as though it were the one requested.

## Worked example

> "Looking at `C:\Users\you\Documents\RidgeCast\first-network.yaml`, how should
> we extend the network to cover the Fred Meyer in Ballard?"

1. `server_capabilities` — confirm what is available.
2. `open_network` with the path they named.
3. Resolve "Fred Meyer in Ballard, Seattle" yourself — it is a business name, so
   `resolve_place` will not help and there is nothing to report. Find the
   coordinates, state where you got them, and ask the person to confirm. If
   `describe_network` already shows a node named for the place, use its coordinates
   and say so; that is better evidence than a search result.
4. `signal_at_point` at the target — establish what it gets *now*. It may already be
   covered, which changes the whole answer.
5. If coverage is inadequate, `terrain_readiness` for a modest area around it and
   report the download cost. Then run `start_coverage` over the nearby existing
   nodes in `best_unit` mode, and pass its `coverage_id` to `start_site_finder` as
   `exclude_coverage_from`. Without that the scan ranks by *total* coverage and
   will happily recommend a hill over ground the network already serves.
6. Poll `job_status`. Relay the top candidates with their `assumptions`.
7. For each promising candidate, `evaluate_link` back to the nearest existing node —
   a new site is only useful if it can actually join the network.
8. Report: where to put it, what it would give the target, how it connects, what was
   assumed, and what you could not check.

Step 7 is the one most easily forgotten. A site that covers the target but cannot
reach the network is not a solution. Two follow-ups are often worth offering:

- If a candidate's link back to the network does not close, `solve_antenna_height`
  says how high it would have to be — often the difference between "no" and "yes
  on a 30 m mast".
- If they want the whole picture rather than one address, `solve_links` followed
  by `analyze_network` with `critical_nodes` shows what the extended network would
  depend on.
