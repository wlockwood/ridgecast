# Analyze network resilience

Use this guide after RidgeCast has calculated the network's directed links. A
directed link is a predicted one-way radio path. Both directions may differ.
After importing or changing sites, use **Settings → Recalculate All Links &
Coverage** in Basic or **Analysis → Recalculate → All Links** in Advanced. Wait
for **Calculation Progress** to finish before running an analysis.

In either mode, **File → Export → Analysis Results → Analysis Table…** opens
the results window. Choose **Run an analysis**, select a category, then choose
the calculation. The result window offers CSV and JSON copy actions.

Switch to **Advanced** to follow the detailed setup and menu paths below.

A **Backbone Hub** is a gateway or central site the rest of the network should
reach. A **Risk Group** is a label shared by sites that can fail together, such
as those on one tower or power source.

1. Select at least one central site in Network, click **Edit selected…**, and
   enable **Backbone Hub** in **Site Parameters**.
2. Add identical **Risk Groups** to nodes that share a tower, power source
   or backhaul. For example, put `Feed A` on both relays powered by that feed.
   Capitalization matters.
3. Choose **Analysis → Analysis Results**, expand **Assumptions**, and review the settings: minimum link
   margin (dB), direction requirement, PHY rate (kbit/s), route objective,
   independence mode, and failure-sweep scope. Name the analysis profile to
   identify these saved assumptions in exported results. For latency routing,
   enable the assumed delay in ms/hop or author directed delays.
   Set PHY rate for throughput estimates; it is not needed for the connectivity
   and node-failure steps below. Set **N-1 sweep scope** to all enabled nodes to
   compare every eligible site; narrower scopes omit rows. **Required service
   direction** chooses whether hub-to-site, site-to-hub, or both directions must
   work for service to count.
4. Choose **Analysis → Network Health → Backbone Connectivity** to establish
   the current service state. Its result appears in **Analysis Results**.
5. Choose **Analysis → Network Health → Critical Nodes / Articulation Points**
   for structural cut points.
6. In Experimental mode, choose **Analysis → Network Health → Single-Node Failure Sweep (N-1, experimental)** to rank
   individual node losses. Compare rows for how many other sites lose their
   path to a hub; coverage, when available, adds area and population impact.
   See [Which loss hurts most?](../concepts/network-analysis.md#6-which-loss-hurts-most).
7. Select exactly two eligible radio nodes, source first, then choose **Analysis → Routes → Best Route**,
   **Best 5 Routes…**, **Independent Routes**, or **End-to-End Throughput**.
   You can also right-click the map and choose **Find Best 5 Routes**. In the
   dialog, choose **Fewer links** or **Most reliable**, then click **Find Paths**.
   Check the named source and destination in the Routes menu or the dialog.
   **Swap direction** reverses the search. **Analysis Results** shows the direction used.
8. Re-run an analysis after changing the network; old results are marked stale.

## Test a shared power or tower outage

Two relays may each provide a backup path for the other. Losing either alone
can leave the clinic connected, yet losing their shared feed can cut it off.

1. In **Analysis Results**, choose **Solve together** for current two-way
   coverage of all active radios. Keep the same direction and minimum margin
   you want to use for the comparison.
2. In Experimental mode, open **Analysis → Network Health → Shared Dependency Outages (experimental)…**. Select
   `Feed A` and check the names and IDs under it. Review missing or duplicate
   labels before interpreting the result. Add any missing assignments in
   the node editor.
3. Select a second dependency to compare the two incidents in separate rows.
   To fail both at once, check **One joint incident**. A site on both lists
   fails once.
4. Choose **Run shared outages**. Compare removed radios, surviving radios
   that lost their path to a hub, and the lost area, people and facilities.
   Copy the CSV or JSON to keep the member lists with the results.

The network stays unchanged. A missing dependency can hide a common point
of failure. An unavailable population or facility total means the evidence
was insufficient to count it.

## Check service and population impact

For service and population impact, open **Analysis → Analysis Results**.
Check **Preview sites and ranges**, then choose **Solve together** and
**Re-run**. This includes hidden enabled radios and restores the baseline
after a candidate-only calculation. For unknown cells, check the local
terrain files and repeat the solve.

Check population sampling separately. If three affected cells have 0, 12
and one missing sample, at least 12 people are affected. Three measured
zeros give 0. Three missing samples leave the estimate unavailable.
Load the missing population tiles and re-run the analysis.

To check a clinic, shelter, or other critical facility, expand **Assumptions**
in **Analysis Results**, then import a facility JSON file or edit the authored
inventory. Attach each facility to a graph node or supply an RF receiver
profile. Select one node, then run **Analysis → Failure & Service Impact → Critical Facility Service**
to compare its failure with the baseline. Unknown RF
inputs remain unknown in the table and CSV.

To compare a change against the same outage, open
[Saved alternatives](create-and-configure-a-network.md#save-and-review-build-alternatives),
review it and choose **Copy frozen network**. Save that JSON in a new file.
Recalculate links for that copy and repeat the same dependency, hub and
service settings. Check missing evidence before interpreting any difference.

To compare relay sites, place and model each candidate site as an enabled,
non-hub network node and calculate links (**Analysis → Recalculate → All
Links**), then select the candidate nodes on the map and run **Analysis → Planning → Rank Candidate Sites**. Set the
optional fixed route pair and dimension weights in **Assumptions**. Each
candidate is added alone to a baseline that excludes all candidates. Coverage
is optional. If a weighted input is incomplete, compare the raw metrics
or supply the missing data. Set weights to zero for dimensions you want
to exclude. Compare scores only within the same run.

See [Network-analysis commands](../reference/network-analysis.md) for exact
requirements and [Network analysis](../concepts/network-analysis.md) for the
graph model and interpretation.
