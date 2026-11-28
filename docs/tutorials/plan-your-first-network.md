# Plan your first network

Import a sample network, inspect a radio path, and map where one site can reach
a portable radio. Then check which sites can reach a hub.

## Before you start

Open RidgeCast from the Windows installer, portable ZIP, or a source build.
See [Install and run RidgeCast](../how-to/install-and-run.md).

SeattleNet is a fictional six-site network set in northwest Seattle. Its sites
and radio settings were made up for this exercise. Five sites are active, and
**Spare Site** is disabled.

Keep all four SeattleNet files in the same folder. Current Windows packages and
the documentation ZIP include them in `example-rm-imports/` under the
documentation root. You can also get the
[Units](../../example-rm-imports/seattlenet_Unit.csv),
[Systems](../../example-rm-imports/seattlenet_System.csv),
[NetData](../../example-rm-imports/seattlenet_NetData.csv), and
[Network](../../example-rm-imports/seattlenet_Network.csv) files here. Keep the
original filenames. The Network file identifies the visible sample network
and influences which radio settings are selected.

Select **Basic** at the top right of the menu bar. RidgeCast remembers your
previous choice. Leave **Settings → Work Offline** off if you need RidgeCast to
download terrain. Allow about 20 minutes after launch, plus any download time.

## 1. Import the sample network

1. Choose **File → New Network**. If another project is open, save changes you
   want to keep. The CSV import adds sites to the open network.
2. Choose **File → Import → Radio Mobile Units (CSV)…** and open
   `seattlenet_Unit.csv`. RidgeCast reads the companion files from the same folder.
3. Acknowledge **Radio Mobile Import** and **Import Warnings** with **OK**.
   **Phinney Hub** has two system assignments. RidgeCast uses the assignment from
   the visible network.
4. Choose **View → Fit to Active Nodes**. The five active sites should appear
   on the map and in the **Network** list.

If the import reports missing files, check that Units, Systems, and NetData
share a filename prefix and folder. RidgeCast calculates directed links for
the imported network in the background.

## 2. Inspect a link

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
   floor. The directions can differ with the radios, antennas, or noise floors.

The 60% **Fresnel clearance** zone is a football-shaped volume around the direct
radio path. Terrain can enter it even when the straight line clears the ground.
Open **Inspector → Path → Radio budget** for the selected direction when
available. See [Evaluate a radio link](../how-to/evaluate-a-radio-link.md).

## 3. Draw coverage

1. Close Link Profile, then click **Phinney Hub** in Network to select just that site.
2. In **Coverage** on the right, select **TX** and choose **Draft**. RidgeCast
   requests coverage automatically when you select sites or change settings.
3. Check **Default evaluation radius around a site** below the presets. A fresh project uses 5 km for
   sites that follow the default. It bounds the area RidgeCast evaluates.
4. Check **Results** for the calculation's progress and outcome. When it
   finishes, expand **Coverage map key** to read the fade-margin colors and
   distinguish cells from the evaluation ring and directional link arrows.
   A completed run can still report missing terrain or no usable paths.

TX asks where the test radio could hear Phinney Hub. A fresh project starts with a
waist-height test radio (3 ft / 0.9144 m above ground) and saves **Vertex Grid**
as its default algorithm. Expand the test-radio summary in Basic to check the
radio modeled in each cell. A reopened project restores its saved coverage
controls. Full calculations use the saved algorithm.
With one site selected, Basic shows its fade margin. Select at least two
eligible sites to see **Multi-site coverage**. After the exercise, switch to
**Advanced** to inspect **Edit test radio** or **Calculation options** in
Coverage. **Reset to defaults** restores the default test radio.
See [Coverage maps](../concepts/coverage.md).

## 4. Check network health

1. Switch to **Advanced** at the top right to expose the **Analysis** menu and
   the node analysis fields.
2. Select **Phinney Hub** and click **Edit selected…** in Network to open **Site
   Parameters**. Tick **Backbone Hub** and close the editor. The change applies
   immediately to the open project. Step 5 writes it to your file.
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

## 5. Save the project

Choose **File → Save As…**, name the project (for example `first-network.yaml`),
and wait for **Saved** in the status bar. Use **File → Open Network…** to reopen
it later. The file includes nodes, systems, calculated links, and coverage
settings. Numeric coverage results and downloads use the local cache. See
[Files and interchange formats](../reference/files-and-formats.md).

## Continue from here

- [Create and configure your own network](../how-to/create-and-configure-a-network.md)
- [Generate and export a coverage map](../how-to/generate-and-export-coverage.md)
- [Find and validate a candidate site in Advanced](../how-to/find-and-validate-a-site.md)
- [Measure how much coverage depends on a site in Advanced](../how-to/analyze-network-resilience.md)
- [Controls and shortcuts](../reference/controls-and-shortcuts.md)
