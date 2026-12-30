---
layout: ../../../layouts/VideoGuide.astro
title: What Is RidgeCast Using?
description: Check which ground, land-cover, and LiDAR data RidgeCast uses for a link, then prepare to calculate it offline.
episode: '08'
youtubeUrl: 'https://www.youtube.com/watch?v=AKivrav8ksM'
download: Cascade-foothills-follow-along.zip
---

## Follow along in the Cascade foothills

1. Extract the ZIP and open `Foothills.json`. Use the README and `Extent.geojson` to find the Alder–Cedar path and prepare the same area. Ground, land cover, and measured surfaces are separate downloads.
2. Open the link profile and look under **Inputs** for the ground source and usable measured-surface samples. Check which data the profile actually used when you change a provider setting.
3. Use **Prepare Data for Offline Calculations → Selected link/pairs**. Check the task from disk, prepare the missing requirements online, then switch to **Work Offline** and refresh the profile.
4. Compare the interior Fresnel clearance with the endpoint warning. In the filmed run, the interior gap improved to +6.4 m and the modeled surface still extended above the antenna at Cedar.

The kit includes `Before.json` and `After.json` for the readiness check and `Results.csv` for the profiles. The ground is from USGS 3DEP. The prepared surface in the lesson came from NOAA Digital Coast LiDAR.

- [Download the saved profile comparison (CSV)](./files/Results.csv)
- [Prepare and verify data for offline calculations](../../docs/how-to/work-offline-and-manage-caches/)
- [Read about data sources and caches](../../docs/reference/data-sources-and-caches/)
- [Download English captions (VTT)](./files/captions.vtt)
