# Plan your first network

Open a sample network, add your own sites, inspect a radio path, and map where
one site can reach a portable radio. Then check which sites can reach a hub.

## Before you start

Open RidgeCast from the Windows installer, portable ZIP, or a source build.
See [Install and run RidgeCast](../how-to/install-and-run.md).

SeattleNet is a fictional six-site network set in northwest Seattle. Its sites
and radio settings were made up for this exercise. Five sites are active, and
**Spare Site** is disabled.

The sample is one file, `example-seattlenet.yaml`, in the RidgeCast folder next
to `ridgecast.exe`. The installer puts it in the installation folder, and the
portable ZIP has it at the top of the extracted folder. In a source build it is
at the top of the repository. You can also
[download example-seattlenet.yaml](../../example-seattlenet.yaml).

Select **Basic** at the top right of the menu bar. RidgeCast remembers your
previous choice. Leave **Settings → Work Offline** off if you need RidgeCast to
download terrain. The exercise takes about 25 minutes, plus any download time.

## 1. Open the sample network

1. Choose **File → Open Network…**. If another project is open, save changes
   you want to keep first.
2. Go to the RidgeCast folder and open `example-seattlenet.yaml`.
3. Choose **View → Fit to Active Nodes**. The five active sites should appear
   on the map and in the **Network** list.

RidgeCast calculates directed links between the sites in the background.

## 2. Add your own sites

You can add a site by clicking the map or by typing its coordinates. RidgeCast
names each new site after the next node number, such as **Node 7**, and gives
it the network's default radio system until you choose another.

Add a site from the map:

1. Find an empty spot on land between the sample sites.
2. Right-click that spot, not a site marker, and choose **Add Node Here**.
   RidgeCast adds the site and selects it.
3. Double-click the new site on the map to open its editor. Under **Site
   Parameters**, change **Name** to `My Map Site` and set **System Profile**
   to **Tutorial Relay**. Close the editor.

Add a site from coordinates:

1. Choose **Edit → Add Node at Coordinates…**.
2. Enter `47.6615` for **Latitude** and `-122.334` for **Longitude**. This spot
   is in Wallingford, east of **Fremont Relay**. Degrees, minutes, and seconds
   such as `47°39'41.4"N` and `122°20'02.4"W` also work. If you have copied a
   coordinate pair, **Paste and Parse** fills both fields.
3. Click **Add Node**. RidgeCast adds the site, selects it, and centers the map
   on it. If the dialog warns that the location is on the equator, on the prime
   meridian, or far from every other site, check for a typo or a missing minus
   sign. **Add Node Anyway** keeps the coordinates as entered.
4. Open the new site's editor as before, name it `My Coordinate Site`, and set
   **System Profile** to **Tutorial Relay**.

RidgeCast calculates links for the new sites in the background. Press
**Control+Z** to undo an addition. The rest of the tutorial uses the sample
sites, but yours stay in the network and appear in later results. See
[Create and configure a network](../how-to/create-and-configure-a-network.md)
for bulk entry and other site settings.

## 3. Inspect a link

1. Double-click **Phinney Hub** in the **Network** list to center the map. With it
   selected, **Control-click** **Crown Hill Relay** in the list to select the pair.
   Zoom in until the two sites and the line between them are clearly separated.
2. Right-click their link or dashed provisional path and choose **Show Link
   Profile**. A provisional path can stay dashed after the profile is ready.
3. Wait for the terrain plot and **Path clearance** summary. If preparation
   reports missing data, open **Downloads** from the bottom-right status bar.
   When downloads finish, choose **Refresh profile**. See
   [Troubleshoot RidgeCast](../how-to/troubleshoot.md) for failed downloads.
4. Compare **Predicted margin · A → B** and **Predicted margin · B → A**.
   Fade margin is signal headroom above the receiving radio's effective noise
   floor. A higher margin means more modeled headroom; zero means signal and
   noise are equal. These numbers alone do not guarantee your radio can decode
   the signal. The directions can differ with the radios, antennas, or noise floors.

The 60% **Fresnel clearance** zone is a football-shaped volume around the direct
radio path. Terrain can enter it even when the straight line clears the ground.
Open **Inspector → Path → Radio budget** for the selected direction when
available. See [Evaluate a radio link](../how-to/evaluate-a-radio-link.md).

## 4. Draw coverage

1. Close Link Profile, then click **Phinney Hub** in Network to select just that site.
2. In **Coverage** on the right, select **TX**. Check **Default evaluation radius
   around a site**. The sample uses 5 km for sites that follow the default.
3. For a quick first pass, click the **Hex radius** value and enter
   200 m (about 656 ft). RidgeCast requests coverage automatically when you
   select sites or change settings.
4. Check **Results** for the calculation's progress and outcome. When it
   finishes, expand **Coverage map key** to read the fade-margin colors and
   distinguish cells from the evaluation ring and directional link arrows.
   A completed run can still report missing terrain or no usable paths.

TX asks where the test radio could hear Phinney Hub. The sample, like a new
project, starts with a
waist-height test radio (3 ft / 0.9144 m above ground) and saves **Vertex Grid**
as its default algorithm. Expand the test-radio summary in Basic to check the
radio modeled in each cell. A reopened project restores its saved coverage
controls. Full calculations use the saved algorithm.
With one site selected, Basic shows its fade margin. Select at least two
eligible sites to see **Multi-site coverage**. After the exercise, switch to
**Advanced** to inspect **Edit test radio** or **Calculation options** in
Coverage. **Reset to defaults** restores the default test radio.
See [Coverage maps](../concepts/coverage.md).

## 5. Check network health

1. Switch to **Advanced** at the top right to expose the **Analysis** menu and
   the node analysis fields.
2. Select **Phinney Hub** and click **Edit selected…** in Network to open **Site
   Parameters**. Tick **Backbone Hub** and close the editor. The change applies
   immediately to the open project. Step 6 writes it to your file.
3. Wait for **Links** in the bottom bar to show **Calculated (N)** with a
   positive link count.
   **Incomplete (N)** means the whole run did not finish. Click the active
   **Links** meter for **Calculation Progress** or open **Downloads** for input
   transfers. To rerun links, choose **Analysis → Recalculate → All Links**.
4. Choose **Analysis → Network Health → Backbone Connectivity**.

In **Analysis Results**, **Two-way** means a site and an eligible hub can reach
each other under the link policy. **Downlink only** means hub to site,
**Uplink only** means site to hub, and **Disconnected** means neither path
qualified. One hop is one qualifying directed link. **Hops** counts the fewest
uplink hops to an eligible hub, with zero for a hub and a dash when no uplink
reaches one. Check the assumptions in the result before interpreting it.

## 6. Save the project

Choose **File → Save As…**, pick a folder of your own such as Documents, name
the project (for example `first-network.yaml`), and wait for **Saved** in the
status bar. Saving under a new name keeps the sample unchanged for next time. Use **File → Open Network…** to reopen
it later. The file includes nodes, systems, calculated links, and coverage
settings. Numeric coverage results and downloads use the local cache. See
[Files and interchange formats](../reference/files-and-formats.md).

## Continue from here

- [Create and configure your own network](../how-to/create-and-configure-a-network.md)
- [Generate and export a coverage map](../how-to/generate-and-export-coverage.md)
- [Find and validate a candidate site in Advanced](../how-to/find-and-validate-a-site.md)
- [Measure how much coverage depends on a site in Advanced](../how-to/analyze-network-resilience.md)
- [Controls and shortcuts](../reference/controls-and-shortcuts.md)
