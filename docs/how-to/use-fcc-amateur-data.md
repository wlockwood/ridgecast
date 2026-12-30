# Use FCC amateur-license data

Use this guide to display nearby FCC amateur records, search the local catalog,
and create planning nodes from license entries.
FCC locations are based on mailing addresses; they may not be where a radio or
antenna is installed. Verify the actual site before relying on a prediction.
Find labels FCC locations as approximate. Census estimates street coordinates
from address-number ranges, so a matched address can appear beside the road or
away from the building footprint.

Switch to **Advanced** at the right end of the menu bar for the full overlay
workflow. In [Custom mode](../reference/controls-and-shortcuts.md#interface-mode-basic-advanced-and-experimental),
set **Layers Drawer** to **Advanced** for the overlay
controls and **Map Viewport** to **Advanced** to draw markers. With an Advanced
**Top Menu Bar**, **Tools → FCC Amateur Licenses** opens the catalog directly
and also offers an overlay checkbox.

1. Click **Layers** above the map and enable **Amateur licenses**. If the local FCC catalog is empty,
   RidgeCast downloads it when online and shows progress below the checkbox.
   If the download fails, expand **Amateur Options → Config** to open **FCC
   Amateur Licenses**, view the error, and retry.
2. Open **Layers → Amateur licenses → Amateur Options → Config** (**FCC Amateur Licenses**) to refresh the FCC ULS amateur catalog later or import local
   FCC files.
3. Choose the license statuses and operator classes to display. Optionally limit
   results to licenses first observed within a recent number of years.
4. Pan to the planning area and zoom to a view at most 20° wide and 15° tall.
   With a loaded catalog, select **Find hams in current view** in **FCC Amateur
   Licenses** while online, or turn on **Automatically geocode the map** to look
   up addresses whenever the visible overlay settles on a local view. RidgeCast
   resolves the visible area first and then caches locations one screen beyond
   each edge, including the corners. Automatic geocoding is off by default.
5. Open **Edit → Find…** or press **Control+F**, also available in **Basic**.
   In **Auto**, enter a callsign (including variable-length prefixes/suffixes,
   wildcards like `K7*`, portable suffixes, or SSIDs), coordinates, a mountain
   name, a county, a node name, or a single-line address. Switch to **FCC** to
   search licensee names or narrow results with the optional single-line
   **Location** filter. Multiple results are sorted closest to your network
   nodes first. A single result jumps to the map as soon as its location is
   available, with a zoom level that suits the result.
6. While online, Find looks up missing street coordinates among the first five
   results and shows progress above the list. **Show on map** becomes available
   when an address resolves. Search by callsign to look up a result farther down
   the list. Use **Create Node here** when the result should become a planning
   node, then check its radio settings.
7. On the map, click an amateur marker to select it; Control-click another
   individual marker to add it. For a grouped marker, use its license selection
   checkboxes. In **FCC Amateur Licenses**, choose the RF system profile before
   calculating links or coverage or creating nodes, then use **Create selected nodes** to make
   planning nodes with that profile.

RidgeCast stores geocoding results in its local FCC catalog and reuses them
across app restarts, catalog refreshes, and overlay toggles. Turning off
automatic geocoding stops new automatic requests and keeps cached markers
available. Dense views cluster after more than 500 filtered licenses are
visible. Co-located licenses remain one link or coverage endpoint.

### Requests and privacy

While online, submitting a single-line street address or city lookup in
**Auto** or **Address** sends the entered text to the U.S. Census street
geocoder (cached matches are also checked and deduplicated). Submitting an
uncached county lookup in **Auto** or **Counties** queries the public U.S.
Census TIGERweb county boundary service once and caches the polygon in the
local SQLite catalog for future offline reuse. FCC callsign and name matching
uses the local catalog. If Find needs coordinates for one of the first five
results, it sends the street, city, state, ZIP and local address row ID to
Census. Coordinates, mountain peaks, and state- or ZIP-only lookups use local data.

Manual and automatic map geocoding download a public nationwide Census
postal-area index if needed, then send the uncached licensees' street, city,
state, ZIP and local row identifiers to Census. The visible and neighboring map
areas and the license filters determine which addresses are selected. An FCC
catalog refresh requests the national archive.

Enable **Settings → Work Offline** for local-only searches. Cached records and
**Import folder…** remain available. Work Offline blocks new FCC and Census data
requests. A request already inside an HTTP call can finish.

### Ham colors modes

**Layers → Amateur Options → Ham colors** offers three coloring modes for amateur markers:

- **License class**: Colors individual licenses by FCC operator class: Technician
  (blue), General (green), Amateur Extra (purple), Advanced (orange), Novice
  (gray), and Technician Plus (cyan). Grouped markers use a neutral cluster color.
- **Site Finder score**: Colors licenses from red (low) to green (high) using the
  Site Finder score of the grid cell at their location. Markers outside currently
  loaded Site Finder results are gray.
- **Link count**: Colors licenses from red (lone / few connections) to green
  (well-connected) by the number of modeled candidate links they have to other
  nearby amateur stations under the selected RF system profile.

**Site Finder score** and **Link count** colors are prepared in the background.
After changing the view, results, or color mode, markers can briefly appear gray
while their new colors are prepared. Selection, grouped-license browsing, and
node creation remain available. Score tooltips show when preparation or scoring
is still running; completed scores and link counts use the same color scale.

When no score batch is running, newly loaded terrain or land-cover data refreshes
cached amateur scores. A running batch finishes against the live data managers
and acknowledges tiles loaded during that work, avoiding repeated restarts. An
external data update during a batch can be included in that acknowledgement;
the batch is not an immutable snapshot of terrain and land cover. Changes to
settings, the network document, or data managers cancel obsolete batches.

When two or more amateur locations are selected, RidgeCast evaluates the links
between them in the background. These exploratory links are separate from the
links in your network. The status bar shows a **Ham links** meter while that runs. Click it to open **Calculation Progress**, where **Stop Calculations**
cancels it. A stopped run is not restarted automatically for the same selection
and settings; change the selection, RF system profile, or other settings to
start a new one.

FCC records contain public mailing addresses. Do not commit the downloaded
archive, extracted records, SQLite database, write-ahead log, or exports that
contain licensee addresses.

For how the FCC files are read and how addresses are geocoded in batches, see
[Import formats and limits](../reference/import-formats.md#fcc-amateur-license-import).
