---
layout: ../../../layouts/VideoGuide.astro
title: Finding the Best Place for a Repeater
description: Rank the same West Seattle hills by coverage area, population, and two-way service to three stops.
episode: '04'
youtubeUrl: 'https://www.youtube.com/watch?v=HqQdiDKGbXg'
download: Follow-along.zip
---

## Follow along in West Seattle

1. Extract the ZIP and start with `START-HERE.md`. Open `example/West-Seattle.ridgecast` in Advanced mode. Prepare the separate USGS terrain tile. The population run also uses a separate WorldPop raster.
2. Run each Site Finder comparison with the same bounds and equipment. Try **Geographic coverage**, **Population**, and **Target points**, then use **Skip Existing Coverage** to ask what a new station adds.
3. Refine a candidate and check both directions in **Link Profile**. Compare how the results change with the objective and whether a refined point stays inside your search area.

The east hill leads the area-based comparisons. The best result for the three stops starts in the west, and all 68 candidates fall short of the required two-way margin at one or more stops.

## Compare the finalists

- [View the finalist map](./files/Finalists.png)
- [Download the ranked results (CSV)](./files/Ranked.csv)
- [Find and validate a candidate site](../../docs/how-to/find-and-validate-a-site/)
- [Download English captions (VTT)](./files/captions.vtt)

The population comparison uses the USA 2020 constrained UN-adjusted grid from [WorldPop](https://hub.worldpop.org/Global1_2000-2020), licensed [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). The kit has the full data credits and model settings.
