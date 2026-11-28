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

1. Edit at least one central node and enable **Backbone Hub**.
2. Add **Risk Groups** to nodes that share a tower, power source, backhaul, or
   another failure domain.
3. Choose **Analysis → Analysis Results** and review the assumptions: minimum link
   margin (dB), direction requirement, PHY rate (kbit/s), route objective,
   independence mode, and failure-sweep scope. Name the analysis profile to
   identify these saved assumptions in exported results. For latency routing,
   enable the assumed delay in ms/hop or author directed delays.
   Set PHY rate for throughput estimates; it is not needed for the connectivity
   and node-failure steps below.
4. Choose **Analysis → Network Health → Backbone Connectivity** to establish
   the current service state. Its result appears in **Analysis Results**.
5. Choose **Analysis → Network Health → Critical Nodes / Articulation Points**
   for structural cut points.
6. Choose **Analysis → Network Health → Single-Node Failure Sweep (N-1)** to rank
   individual node losses.
7. Select exactly two eligible radio nodes, source first, then choose **Analysis → Routes → Best Route**,
   **Best 5 Routes…**, **Independent Routes**, or **End-to-End Throughput**.
   You can also right-click the map and choose **Find Best 5 Routes**. In the
   dialog, choose **Fewer links** or **Most reliable**, then click **Find Paths**.
   Check the named source and destination in the Routes menu or the dialog.
   **Swap direction** reverses the search. **Analysis Results** shows the direction used.
8. Re-run an analysis after changing the network; old results are marked stale.

For service and population impact, first select multiple radio sites and
calculate coverage in **Best serving site** mode (**Coverage → Multi-site
coverage → Best serving site**, internally **Best Unit**). Treat success
probabilities and throughput as scenario results derived from the displayed
assumptions, not field measurements.

To check a clinic, shelter, or other critical facility, expand **Assumptions**
in **Analysis Results**, then import a facility JSON file or edit the authored
inventory. Attach each facility to a graph node or supply an RF receiver
profile. Select one node, then run **Analysis → Failure & Service Impact → Critical Facility Service**
to compare its failure with the baseline. Unknown RF
inputs remain unknown in the table and CSV.

To compare relay sites, place and model each candidate site as an enabled,
non-hub network node and calculate links (**Analysis → Recalculate → All
Links**), then select the candidate nodes on the map and run **Analysis → Planning → Rank Candidate Sites**. Set the
optional fixed route pair and dimension weights in **Assumptions**. Each
candidate is added alone to a baseline that excludes all candidates. Coverage
is optional; raw resilience, route, and known facility gains appear beside the
score. Compare scores within the same run.

See [Network-analysis commands](../reference/network-analysis.md) for exact
requirements and [Network analysis](../concepts/network-analysis.md) for the
graph model and interpretation.
