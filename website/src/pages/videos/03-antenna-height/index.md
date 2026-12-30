---
layout: ../../../layouts/VideoGuide.astro
title: How High Should Your Antenna Be?
description: Solve for one receiver near North Bend, then compare how mast height changes coverage across the valley.
episode: '03'
youtubeUrl: 'https://www.youtube.com/watch?v=hWUR5976yRE'
download: Follow-along.zip
---

## Follow along near North Bend

1. Extract the ZIP and open `project/North-Bend-5m.yaml`. Use `project/Follow-along.md` to prepare the separate USGS 3DEP ground tile, about 474 MB.
2. Open **Link Profile → Heights** and solve for the source antenna at 60% Fresnel clearance. Preview the proposed geometry before changing a site.
3. Run **Transmitter Height Impact** for 5 m and 15 m, then check the five-height sweep. Open `project/North-Bend-15m.yaml` and compare ordinary Two-way coverage with the outbound estimate.

At 15 m the model clears the 60% boundary on the path to Riverbend by about 0.34 m. The modeled outbound coverage is 12.74 km². Requiring both directions reduces that to 10.39 km².

## Compare the saved results

- [Open the interactive height comparison](./files/Compare.html)
- [Open the five-height coverage animation](./files/North-Bend.gif)
- [Get the area results by height (CSV)](./files/Height-results.csv)
- [Compare transmitter heights in RidgeCast](../../docs/how-to/generate-and-export-coverage/#compare-transmitter-heights)
- [Download English captions (VTT)](./files/captions.vtt)
