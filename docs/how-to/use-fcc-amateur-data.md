# Use FCC amateur-license data

Use this guide to display nearby FCC amateur records, search the local catalog,
and create planning nodes from license entries.

Switch to **Advanced** at the right end of the menu bar for the full overlay
workflow. In [Custom mode](../reference/controls-and-shortcuts.md#interface-mode-basic-and-advanced),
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
   With a loaded catalog and no operation running, select **Find hams in current
   view** in **FCC Amateur Licenses** while online. This sends ungeocoded licensee
   mailing addresses from the area to the U.S. Census batch geocoder. A newly
   downloaded catalog may have no locations to show until you geocode them.
5. Open **Edit → Search…** or press **Control+F**, also available in **Basic**.
   Enter a callsign or licensee name to search cached licenses. Street address,
   city, state and ZIP can narrow that lookup. With callsign and name blank,
   those geographic fields search for map locations. A coordinate is also a
   local map lookup.
6. Select a result and use **Show on map** or **Create Node here** when it should become a planning
   node (or **Create selected nodes** for multiple records).
7. Choose the RF system profile under **Amateur Options** (or **FCC Amateur Licenses**) for created nodes and amateur-link analysis before
   calculating links or coverage from selected amateur locations.

RidgeCast does not geocode the complete national catalog. It processes nearby
addresses in batches and caches the results. Dense views cluster only after more
than 500 filtered licenses are visible; co-located licenses remain one link or
coverage endpoint.

### Requests and privacy

While online, submitting **Search** with a street address or city and with
callsign and name blank sends the entered street, city, state and ZIP together
to the U.S. Census street geocoder, even when there are cached matches. A
city-only search can be submitted and return no match from Census. Callsign or
name lookups, coordinates, and state or ZIP alone use local data.

**Find hams in current view** downloads a public nationwide Census postal-area
index if needed, then sends the selected licensees' street, city, state, ZIP and
local row identifiers to Census. The visible map area and license filters
determine which addresses are selected. An FCC catalog refresh requests the
national archive.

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
