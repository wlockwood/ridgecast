# Create a node coverage report

Open **File → Export → Analysis Results → Coverage Reports…** in Basic or
Advanced. In Advanced you can also choose **Analysis → Reports…**. Use the
report to rank the radios in a completed full Coverage
calculation. Choose **People covered** or **Area covered**. Each row shows both
measures for that radio.

1. Select the radios you want to compare in Network or on the map. In the
   **Coverage** panel, choose the range
   and direction. For multiple radios, use **Two-way**, or choose **Best serving
   site** or **Coverage redundancy** under **Multi-site coverage** for a
   **TX** or **RX** run. These choices retain each radio's result.
   For one radio, any direction works. RidgeCast uses the test radio shown
   in Coverage. To change that radio, switch to Advanced and open **Edit test radio**.
   Selecting radios or changing coverage settings starts a background calculation;
   see [Generate and export a coverage map](generate-and-export-coverage.md#calculate-coverage).
2. Wait for **Coverage → Results** to show the completed run. To compare all
   active radio sites, use **Settings → Recalculate All Links & Coverage** in
   Basic or **Analysis → Recalculate → Coverage for All Active Radio Nodes**
   in Advanced. The report ranks the radios evaluated in that run. **Unique
   contribution of one site** also evaluates the other active radios, so they
   appear in the report.
3. In **Reports**, choose **Generate report**. Edit the title and column headings
   under **Customize headings**. Empty fields use the standard headings. The
   preview and export update as you edit and switch rankings. Heading edits
   are kept in the Reports window for the current network session. Click a
   network node's name in the preview to select it in RidgeCast. Ctrl-click
   to toggle its selection, or double-click to center it on the map.
   Expand **Run settings** below the rankings for the effective cell radius,
   coverage cutoff, propagation, and test radio settings.
4. Choose **Save HTML…** to save a standalone report. Open it in a browser
   to share or print it. The preview and exported report show the direction,
   frequency, and qualifying fade margin above the rankings. In the saved
   HTML, use **[map]** in a row to open a pin at that radio's location in
   Google Maps. Below the table, a static map shows all evaluated radios
   with a 10% margin around their extent. It uses the basemap selected at
   export time when tiles are available. The HTML embeds the map image so
   it can be viewed offline and includes the run settings below it.

## Read the rankings

The report uses the completed grid before display smoothing and filtering.
A cell qualifies when its margin for that node reaches the report's minimum.
The minimum is the higher of the Marginal threshold and the run's coverage
cutoff. Two-way coverage requires both directions through
the same node. Missing terrain can reduce a node's modeled footprint.

Each qualifying cell contributes its geographic area to every node that reaches
it. The area includes cells over water. Population estimates use WorldPop 2020
data loaded when you generate the report. Overlap can credit the same people
or area to multiple nodes. Summing rows therefore counts overlaps more than once.

**Partial** population rows use the cells with a valid WorldPop sample. They
are sorted by that available estimate, so the order may change as data becomes
available. **Unavailable** means the node has qualifying area with no valid
WorldPop samples and receives no population rank. A node with zero qualifying
area has zero modeled population. Generate again after population data loads
or after running a new coverage calculation.

Use **Guide** in the Reports window for the same workflow while you work.
See [Coverage maps](../concepts/coverage.md) for the RF and population models.
