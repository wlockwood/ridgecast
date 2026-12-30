# Share an interactive map

To share sites that recipients can open and edit together in RidgeCast,
use an [online network invitation](share-an-online-network.md).

Choose **File → Export → Interactive Map (HTML)…** in Basic or Advanced to save a
network as one HTML file. Your recipient can double-click it to open it in a
browser, pan and zoom, inspect sites, and open included link profiles. The
standard export loads the OpenFreeMap background as the reader pans and zooms.
The browser requests tiles for the area in view. The shared site, link, and
coverage records stay in the HTML.
The shared sites, links, coverage, and profiles also work offline on a plain
background.

## Share coverage without site records

Choose **Coverage only** when readers need to see where coverage is predicted.
**Coverage shapes can suggest site locations**, especially when a single radio
contributes. Anyone with the HTML can read the geographic boundaries and band
of every shared cell. Review the footprint before sending the file.

1. Choose **All visible sites** or **Selected sites**. Only enabled, visible
   radios in that group contribute. RidgeCast prepares the coverage in the
   background and may download terrain under your desktop settings.
2. Leave **Allow OpenFreeMap background** off to prevent remote tile requests.
   If you allow it, readers still start on a plain background. Turning on
   **Basemap** in the browser sends requests to OpenFreeMap that reveal the
   area in view and the reader's IP address. Hosting the HTML also requires
   the browser to request the file from the host.
3. Review **Map contents** for the direction, actual grid radius, cutoff,
   cell count, extent, legend with counts and exact HTML size. **Choose file…**
   suggests `ridgecast-coverage.html`. Use a neutral filename, since recipients
   can see it. Click **Export map** and open the result to check the coverage.
   When source data changes during preparation, RidgeCast refreshes the estimate.
   If repeated changes pause the estimate, close and reopen the dialog to retry,
   or choose a smaller coverage scope.
   If another change is detected before publishing, RidgeCast keeps the previous
   file. Review the refreshed contents before exporting again.

The map groups the strongest predicted fade margin in each cell into discrete
bands in dB, even when the desktop uses smooth colors. Purple **Unknown** cells
have no estimate. A blank area has no shared cell. A positive margin alone
does not guarantee reception. The browser fits the view to the exported cells.
Use **RF coverage**, **Opacity**, pan, zoom and **Fit** as usual.

The HTML omits the project title, sites and their coordinates, radio names,
IDs, custom fields, overlays, links, profiles, per-radio results, serving-site
colors, exact margins and Google credentials. Site and link controls are
unavailable. Switching between export types clears the destination so you
can choose a suitable filename for each audience.

Exports require at least one cell and support up to 100,000 cells and 24 MiB
of HTML. For a smaller file, choose fewer radios, shorten the coverage range
or increase the cell radius. **Cancel export** keeps any previous file.
Before replacing a file, RidgeCast checks that the network and coverage inputs
still match the preview, even if you closed the dialog. If you switch networks,
move a contributing radio or change the cutoff during export, review the
updated map and export again. Renaming a site alone leaves the coverage valid.

## Choose what to share

Leave **Coverage only** off for a network map with clickable sites.

1. For a map with calculated links, wait for RidgeCast to finish calculating
   them. To start a network-wide calculation in Basic, use **Settings →
   Recalculate All Links & Coverage**.
2. Open **File → Export → Interactive Map (HTML)…**. **All visible sites** includes
   every site whose **Hidden** setting is off, even off-screen sites,
   disabled sites, and markers. **Selected sites** includes only sites
   you selected whose **Hidden** setting is off. Hold **Control** and click
   a site on the map to add or remove it from the selection. Open **Sites
   included** to check the names and coordinates. Each exported link has
   both endpoints in that list and a calculated result.
3. With **Include RF coverage** on, RidgeCast prepares coverage for every
   enabled radio in the export. With **All visible sites**, this includes
   unselected radios. The HTML includes a **Best serving site** view and
   a separate **Fade margin** layer for each enabled radio. If exactly one
   shared site is selected on the desktop, the HTML opens with that site
   selected. To open on one site and still share the whole network, select
   that site on the desktop and keep **All visible sites**. **Map contents**
   shows **Opens with [site name] selected** and lists **Coverage
   contributors**. With no single shared site selected, the HTML opens in
   **Best serving site**. Turn off **Include RF coverage** to share the
   sites and links without coverage.
4. Open **Custom site fields** to choose any extra fields to share. The file
   always includes the shared sites' names, coordinates, and available radio
   details such as antenna height, transmit power, receiver sensitivity, and
   antenna gain. Anyone with the HTML can read the information it contains.
5. Review **Estimated HTML file size**, use **Choose file…** to pick a
   destination, and click **Export map**. The estimate includes the viewer
   and any coverage layers and anticipated profile data. The
   completion message reports the actual size. The HTML limit is 24 MiB
   (about 25 MB). For a smaller file, set **Coverage detail** to **Reduced**,
   share fewer sites, or clear **Prepare link profiles**. The link lines and
   their calculated details are still included with profiles off. File size
   depends on the number of radio layers, their detail, and the profiles.

RidgeCast prepares coverage and profiles in the background and may download
terrain under your current terrain settings. **Close** stops preparation
for the estimate. After you click **Export map**, **Cancel export** stops
the export, and **Close** hides the window while work continues. Any earlier
file at the chosen location stays in place when the export reports cancellation.
Reopen the window from **File → Export → Interactive Map (HTML)…** to check progress.
After saving, use **Open map** to check the sites, coverage, and link details
before sharing the file.

## Explore the shared map

- Click a site or choose it in the site list to see its coordinates and
  details. The map shows only that radio’s coverage, colored by how far
  the predicted signal is above the receiver noise floor. A positive margin
  does not guarantee the radio can decode it. A marker,
  disabled radio, or site with no available coverage still shows details.
- Use **Best serving site** above the map, or click empty space, to clear
  the selection. Each covered area is colored by the radio that serves it
  best. The network view also marks areas with unavailable terrain.
- Click a link or choose it in the link list to see the available directions
  and the exported path profile. The chart shows terrain and clutter along
  the link and the clearance around the radio path. The stored link and
  profile margins compare predicted signal with the receiver noise
  floor. Profile preparation can use newer terrain data, so the stored and
  profile numbers can differ. The viewer shows the profile source and
  preparation time and reports unavailable profiles.
  Links that cross 180° longitude keep their map lines and stored results.
  Terrain charts for those links are unavailable.
- Use the layer controls to show or hide coverage, links, sites, and the
  background map. Use the coverage opacity control to see roads or terrain
  beneath the RF colors. The RF coverage panel explains the colors and lists
  the contributing sites.
- Use **Fit** to return to the exported area. With the map focused, use the
  arrow keys to pan, the plus and minus keys to zoom, **Home** to fit, or
  **Escape** to clear the selection.

The HTML is a snapshot. Export again after changing the network or coverage
settings. The browser needs internet access for the basemap. The embedded
sites, links, coverage, and profiles remain available on a plain background
when the reader is offline, the tile provider is unavailable, or the browser
cannot start WebGL graphics. RidgeCast tested local-file viewing in Microsoft
Edge and Firefox on Windows.

## Include a fixed Google Maps preview

Use this option when you can host the HTML on an approved HTTPS website. It
replaces the live OpenFreeMap background with a separate **Google Maps preview**
button. The main interactive view uses a plain background. A reader can open
the preview to see one fixed road or satellite image with the current coverage layer,
sites, and links drawn over it. A copy opened from disk still offers the
interactive view and its link charts. The Google image loads on the approved
website when the reader has internet access.

1. Enable **Maps Static API** in a billing-enabled Google Cloud project.
   Restrict the API key to Maps Static API and the address of the HTTPS
   website hosting the export, such as `https://maps.example.org`.
   Get the URL signing secret from Maps Static API Credentials.
   [Google's key restrictions](https://developers.google.com/maps/api-security-best-practices#protect-static-web-api-usage)
   · [Google's URL signing instructions](https://developers.google.com/maps/documentation/maps-static/digital-signature)
2. In the RidgeCast export dialog, check **Include Google Maps preview**.
   Enter the API key and URL signing secret. Select **Satellite imagery**
   for an aerial background. Leave it clear for a road map.
3. Export and host the HTML, then test **Google Maps preview** from the
   hosted page. Close the preview to pan, zoom, and inspect link profiles
   in the main interactive view.

The HTML contains the API key and signed image URL, so anyone with the file
can read them. RidgeCast keeps the signing secret out of the export. Opening
the preview sends a request from the reader's browser directly to Google
with the map center, zoom, and website address. The browser draws RidgeCast's
data over the image and keeps Google's attribution visible.

For related formats, see [export a coverage image](generate-and-export-coverage.md#export-a-coverage-image-pngjpeg)
and [export GIS data](import-overlays-and-export-gis.md#export-network-and-coverage-data).
