# Explore the offline starters

Open **File → Starter Scenarios** in either interface mode. Save your work
if prompted. RidgeCast builds a private set of synthetic terrain and land
cover on this computer, fits the map, and selects the first radio for
coverage. The map uses relief in place of internet imagery. RidgeCast hides the
amateur station overlay so you can enter 3D and restores your previous
overlay setting when you leave the exercise.

| Scenario | Try this |
| --- | --- |
| Mountain Mesh | Compare the Lookout coverage shadow with the panorama. Move an antenna above the ridge. |
| Urban LoRa | Compare the two Civic radios. Find the city blocks that lose coverage at street level. |
| Coastal Backhaul | Inspect a path from the cape toward the pilot boat over the water. |

1. Select a link and open Link Profile. Switch to 3D and inspect the Fresnel
   envelope. Return to 2D and select a radio to display coverage again.
2. Switch to Advanced mode. Place a [viewshed](../how-to/inspect-a-viewshed.md)
   observer by the first site. Try a 2 km radius and include land cover.
3. Compare [Site Finder](../how-to/find-and-validate-a-site.md) results in
   the visible area. Use small search areas around the network and area
   weighting. There is no synthetic population catalogue.
4. Choose **Analysis → Optimize Network Sites** and enable **Use markers**
   to compare the three suggested sites. Try pinning a site and solving
   again. See [site portfolios](../how-to/optimize-network-sites.md).
5. Open **Analysis → Channel & Tone Planner**. The first radio is locked.
   Inspect changes to the other radios before applying. Undo restores
   the previous assignments.

These are fictional exercises. The coordinates, channel examples and
heights have no geographic or regulatory meaning. Work Offline stays on
while exploring. **File → New Network** or opening another project
restores your previous sources. Saving a copy keeps the network only.
Reopen the starter for the generated landscape.

## From the command line

Run these commands from the same folder. Choose a new directory for
each scenario. Replace `mountain` with `urban` or `coastal` as desired.

```text
ridgecast-cli starter mountain --out lesson
ridgecast-cli links lesson/network.ridgecast --offline --cache-dir lesson --workspace lesson
ridgecast-cli coverage lesson/network.ridgecast --project --offline --cache-dir lesson --workspace lesson
```

The desktop and CLI embed the network files and terrain generator on all
three platforms. Never merge the generated cache into a real survey cache.
