# Prioritizing connectivity and construction

Connectivity opportunity and the benefit of building the next site answer
different planning questions. A candidate graph describes possible connections;
it does not say which sites are built, what they cost, or where service is missing.

## Link Connectivity Potential

Switch to **Advanced**, then choose **View → Links → Connectivity Potential**.
Links are colored by recursive
connectivity on both sides. Pending links are neutral gray while the worker runs;
hover a scored link to see its score and the two side totals.

The analysis graph contains enabled, non-hidden radio nodes. Each unordered pair
is one logical connection, qualifying only when **both directions** have finite
stored fade margin at or above the global minimum. RidgeCast also calls this
stored number SNR: received signal level minus the effective noise floor.
Find the global **Visible Link Threshold** in **Settings → Fade Margin Settings**.
Eligibility means passing this signal cutoff; it does not establish decoding
success or reliable communication. Marker nodes, self-links,
and duplicate directions contribute no extra credit. Map selection and mode
display filters do not change this analysis graph. Both drawn directions share
one score; one-way pairs are omitted after analysis completes.

For each tested connection:

1. Remove it in both directions, then run breadth-first searches from its ends.
   Each search visits a node once, at its shortest hop distance.
2. Consider each other logical connection once. Its distance from a root is the
   smaller hop count of its endpoints. Assign it to the closer root; split equal
   distances equally. Ignore connections unreachable from both ends.
3. Give a connection at depth `h` credit `β^h`. Default `β = 0.5` gives direct
   incident connections full credit, then 0.5, 0.25, etc. There is no fixed hop
   limit. At `β = 0` only direct connections count; `β = 1` counts all assigned
   connections fully. Cycles cannot add repeated credit.
4. Start each side at 1 for the tested connection. Combine side totals `A` and
   `B` using `2AB / (A+B)`, their harmonic mean.

In the star-shaped examples below, the tested connection joins the hubs. Each
hub has 99 connections to its own separate leaf nodes, and there are no other
connections. The leaf-to-hub example also has only the listed direct connections.

| Example | Side totals | Potential |
| --- | --- | --- |
| Isolated pair | 1 and 1 | 1 |
| Two hubs each with 99 other direct connections | 100 and 100 | 100 |
| Leaf connected to a hub with 99 other direct connections | 1 and 100 | About 1.98 |

This favors substantial support on **both** sides, keeping a leaf from inheriting
a large region's full value. Shared cyclic neighborhoods are partitioned by
shortest distance; ties split credit independently of import order.

In **Advanced**, open **View → Links → Link View Settings… → Connectivity Potential** to adjust hop
retention, minimum potential, palette, or fixed/relative coloring. Fixed coloring
defaults to a high-end reference of 100; samples illustrate scores 1 and 100.
Relative coloring stretches over scored links passing display filters; equal
scores use the low color. This section has no distance or per-view fade-margin
filters: use hop retention and minimum potential to focus on connectivity.
Changing hop retention reruns scoring; colors and the minimum-potential filter
reuse completed scores. The [Link View Settings reference](../reference/link-view-settings.md#connectivity-potential)
includes the full equations and window controls.
Image export uses the same scores and waits for the current analysis to finish.

This is a custom opportunity heuristic. A redundant connection inside a dense
region may score highly. A conventional alternative, **edge betweenness**, measures
the share of shortest paths using a connection and divides credit among alternate
paths. It addresses transit and bottleneck importance, a different question from
neighborhood richness. See the [NetworkX edge betweenness definition](https://networkx.org/documentation/stable/reference/algorithms/generated/networkx.algorithms.centrality.edge_betweenness_centrality.html).

## Node Harmonic Connectivity

Choose **View → Node Colors → Harmonic Connectivity**, or **Harmonic connectivity**
in the Network list sort control for highest scores first. The map uses relative
colors over eligible radios. Hover to see the raw score and each hop band's
reachable-radio count and contribution. Selection does not alter
it. Coverage's **Best serving site** (Best Unit) and **Unique contribution of one
site** (Unique Coverage) questions override node-icon colors, so the Node Colors
choices are disabled with an explanatory tooltip. To use Harmonic Connectivity,
choose **Strongest signal / fade margin** under **Multi-site coverage** or
clear **Unique contribution of one site** in the Coverage panel,
then **View → Node Colors → Harmonic Connectivity**.

For node `v`, the score is `Σ 1 / d(v,u)` over all other reachable radios `u`.
Distance `d` is the shortest hop count in the same threshold-qualified two-way graph. Each
node counts once; unreachable nodes contribute zero. Direct neighbors contribute
1, two-hop neighbors 0.5, three-hop neighbors 1/3, etc. Isolates score zero.
There is no dependence on link potential's adjustable hop retention.

This is standard harmonic centrality, chosen because it handles disconnected
networks and values breadth and short paths. It discounts long paths more slowly
than link potential's default exponential discount. Chain centers rank above
their leaves. A leaf beside a dense region can still have useful reach; a leaf
far down a chain receives much less credit for that region. See the
[harmonic centrality definition](https://networkx.org/documentation/stable/reference/algorithms/generated/networkx.algorithms.centrality.harmonic_centrality.html)
and Boldi and Vigna's [Axioms for Centrality](https://arxiv.org/abs/1308.2140).

Existing **Connectivity Health** uses direct link counts or a reliability estimate
from one selected node. It does not provide this recursive ranking. Existing
area/population Site Score views and list sorts answer separate service-opportunity
questions and can be compared alongside connectivity.

## Population, land area, and actual build order

Construction decisions need an already-built baseline and a clear objective.
A next-build measure is `U(baseline + proposal) − U(baseline)`, optionally divided
by cost. Utility might be newly served population, newly covered land, newly
connected existing sites, or additional independent routes.

Population should use the **union of newly served coverage cells**, weighted by
residents per cell. Land area should likewise count unique cells at their physical
area. Multiplying centrality by a site's population total can repeatedly credit
the same residents and blend unlike quantities without an explicit objective.

RidgeCast's [candidate-site comparison](../reference/network-analysis.md) already
evaluates up to 512 sites independently against a baseline excluding the candidates,
with coverage, population, resilience, route, and facility ingredients. It requires
a non-candidate backbone. Its coverage credit is not gated on joining the backbone
and does not include all coverage made useful when other sites are reconnected
through a candidate. Use reported reachability and service dimensions together;
the combined score is not a complete construction schedule.

Two proposed relays can be useful only when built together. Such dependencies
need connected packages or construction stages, rather than a standalone node
color or greedy single-site ranking. Use the new topology views to shortlist
connectivity opportunities before those deployment studies.

## Checking a finalist

Suppose a hub serves three cells. Two isolated repeaters could serve six
more if they could reach the hub. A hilltop with eight new cells can win a
scan yet add zero connected cells if it has no qualifying path. A bridge
that reaches just one new cell itself could bring all six into service.
Overlapping coverage in that town counts once.

[Compare Builds](../reference/network-analysis.md#compare-builds) tests the
options on a fixed set of radio predictions. To check a decision independently,
[pin the proposed sites](../how-to/find-and-validate-a-site.md#verify-pinned-finalists)
and verify their exact locations. Full CPU ranks eligible builds by gained
cells on a common grid. It uses the analysis direction for both user links
and hub reachability. Two-way user service needs both directions at the same
repeater. A handheld cannot relay traffic between sites. Local service drops
the hub requirement, so the isolated town may already count in that baseline.
For population or facility priorities, read those columns in Compare Builds
separately.

## Test which assumptions reverse a choice

Suppose the east site reaches more homes at the current reserve. Some of
those signals are weak. Would the west site serve more cells if every path
needed another 3 dB? Test that specific change before buying a kit.

1. Prepare local terrain and any enabled land cover and surface layers.
   In a project of up to 32 nodes, select every proposed host on the map.
   Use enabled project repeaters that are willing hosts and have no hub
   role. Leave at least one other radio enabled. The other active radios
   form the baseline, including hidden ones.
2. Open **Analysis → Planning → Compare Builds…**. Choose **Cells gained**,
   the service direction and local or connected service. Connected service
   needs an active baseline hub. Check placement separately. Sensitivity
   requires **Use Site Finder placement constraints** off.
   - For **1** kit, select exactly two hosts and open **Sensitivity • one kit**.
   - For **2** kits, keep all 3–8 proposals selected. Use Compare Builds to
     shortlist two pairs. Open **Sensitivity • two kits** and choose two
     site IDs each for **A** and **B**. They may share one site.
     Pair sensitivity requires no active Site Finder rules. If rules apply,
     keep the screened comparison for eligibility decisions.
3. Name the unmodified reference, for
   example *Nominal*. Use **Add case** for up to 12 independent changes.
   Give each a distinct name, source and rationale. For *High reserve*,
   if the current minimum is 5 dB and you want 3 dB more, enter **8 dB**.
   Values are absolute. No combinations are generated.
4. Review the upper bound on Full CPU coverage solves, then choose
   **Run sensitivity**. Each full batch checks the baseline, both choices
   and the full host pool. The last solve establishes the common grid
   and data sources. Only the two chosen builds compete. The absolute
   limit is 52 coverage solves, and large projects can reach the work
   limit sooner. Try shorter ranges, coarser cells or fewer cases.

For example, if eight hosts offer space, keep all eight selected while
comparing **A** (#4 and #7) with **B** (#4 and #81). The other five
proposals provide no service or relay paths for either pair. Deselecting
them would put those enabled radios into the baseline. Changing the
selection resets the pair choices. Site-specific cases must concern a
baseline radio or a member of A or B. An outage at #4 affects both pairs.

**Reserve** changes the minimum margin, applied in 0.1 dB steps. Local
service can reuse complete directional margins from the same run.
Connected service rechecks links and requires a reserve at or above
the link retention cutoff. **Height**
sets metres above the radio's existing ground or surface reference.
Use the project site ID. Height and applicable noise changes trigger
fresh Full CPU calculations.

**Noise** sets one site's receiver noise figure in dB. It can affect
incoming network links in connected studies. For local service, choose
uplink or two-way with [atmospheric noise](../reference/propagation-settings.md)
enabled for 20–30 MHz. Ordinary coverage uses rated sensitivity, and
the downlink receiver is the handheld. A compatible measured floor
takes precedence over noise figure. Cases with no applicable receiver,
a matching measurement or an unchanged figure are omitted.

A dated reading with age checking enabled could expire between solves.
Sensitivity stops before calculation if such a reading exists on a
radio using Automatic or Measured override for connected service or
atmospheric coverage. This also covers the test receiver for atmospheric
coverage. On a project copy, select **Modeled only** for those radios,
or review the readings before disabling age checking. Atmospheric month
and UTC hour come from your saved settings.

**Role** lets User radios forward over available links in a connected
study. Only repeaters serve cells. **Outage** removes one site's service
and transit while preserving the study area. Each choice uses the same
grid and counts all cells served after the change, including overlap
only once. Cell counts are independent of population.

Read the minimum and maximum service and the winner for each tested
scenario. Counts include the reference and carry no probability estimate.
Incomplete comparisons are omitted from wins, ties and ranges. Missing
reference evidence prevents a new report. The smallest tested reversal is
shown separately for each assumption and site. A tied reference has no
winner to reverse. If different cases favor different sites, the report
names two conflicting cases and suggests a measurement or record to
check, even when the reference ties. For example, sample the margin at
the edge of service for both proposals and compare the observed fades
with the tested reserves. Try another nearby value to narrow the interval.

**Cancel sensitivity** keeps the last accepted result. The project radios
stay unchanged. Use **Copy sensitivity JSON** to retain the authored cases,
radio locations, settings, requested and actual grid, source fingerprints
and omissions before switching projects. Treat exported coordinates as
private. Repeating a study needs the matching local datasets. Pair reports
use schema 2 and include the full host list, both memberships and four
receipts per verified batch. One-kit reports keep schema 1. Return to
Compare Builds to review which proposal to save or apply.
