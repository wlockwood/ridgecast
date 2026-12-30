# Optimize a network of sites

> **Experimental.** Switch to **Experimental** mode to use this. Verify its results before acting on them.

Start with a local network with at least one enabled radio and cached
elevation. Use **Analysis → Optimize Network Sites**. The optimizer
uses cached data only. Missing terrain can remove candidates and links.

1. Set the coverage range, minimum service margin and minimum two-way
   backbone margin. **Fill gaps** subtracts existing service on this grid.
   Leave **WorldPop** clear for area weights. Enable it with cached
   population data to count people.
2. Choose **Use markers** to propose sites from the map. Otherwise RidgeCast
   samples local peaks across the target. The default target surrounds the
   network. Enter additional options under **Target polygon, facilities and
   inventory** to supply a polygon, inventory or mast choices.
3. Set the number of new sites, total budget, minimum spacing between new
   masts, maximum hops to the existing network and backup bonus. Choose
   **Optimize**. Each mast costs one unit unless you supply configurations.
4. Select a row to preview the sites and backbone links in yellow. Green
   dots sample newly covered points on the 2D map and on loaded 3D terrain.
   The report counts every grid point. Compare the weighted gain, the
   largest loss after one new site fails, and the per-site contribution.
   A bridge may add little directly but keep several other sites connected.
5. **Pin** a candidate to require it or **Ban** it to exclude it. Both
   re-run the search on the retained RF matrix. If no portfolio fits,
   release a pin or adjust a constraint. **Apply Portfolio** adds all
   selected nodes. Undo removes the group together.

### Reproduce a study

The optional settings below use latitude then longitude. The polygon
defines demand. Exclusions apply to candidate locations. Costs share the
same units as the budget. A facility's weight adds to the area or population
objective and its optional baseline margin can mark it as served.

```json
{
  "polygon": [[43.48,-78.53],[43.52,-78.53],[43.52,-78.47],[43.48,-78.47]],
  "facilities": [{"lat":43.50,"lon":-78.48,"weight":10,"baseline_db":-3}],
  "configurations": [{"height_m":8,"cost":1},{"height_m":20,"azimuth_deg":90,"cost":2}],
  "exclusions": [{"id":"lake","vertices":[[43.49,-78.52],[43.50,-78.52],[43.49,-78.51]]}],
  "excluded_classes": [11],
  "demand_count": 2000,
  "candidate_count": 100
}
```

The CLI accepts the same JSON object with `--request`. Supply
`--inventory inventory.csv` for a CSV with the header `id,lat,lon`.
For example, in PowerShell

```powershell
ridgecast-cli optimize network.ridgecast --offline --request '{"constraints":{"max_sites":4,"budget":6,"spacing_m":500,"max_hops":3}}' --json
```

For MCP call `optimize_network_sites` with `session_id` and `request`.
Poll `job_status`. Repeat with only `constraints.pin` or `constraints.ban`
changed to reuse the latest compatible matrix. Both are lists of site IDs.
Use `inventory_nodes` for project IDs or `inventory` for objects with
`id`, `lat`, `lon` and optional `configurations`. Set `system_id` to use
a project radio system. Desktop constraints use the visible controls.
See [how portfolios are compared](../concepts/site-portfolios.md).
