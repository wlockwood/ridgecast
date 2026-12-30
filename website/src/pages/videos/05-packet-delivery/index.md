---
layout: ../../../layouts/VideoGuide.astro
title: Will Your Message Actually Get Through?
description: Trace a modeled message from Bainbridge Island to Seattle and see what happens when one relay stops forwarding.
episode: '05'
youtubeUrl: 'https://www.youtube.com/watch?v=vnoLZTfKy9A'
download: Two-shores.zip
---

## Follow along across Puget Sound

1. Extract the ZIP. Open `Two shores.json` and follow the README to prepare the separate USGS terrain tile.
2. Open **Packet Delivery → Two-Point: Single Point**. Enter the two handhelds using the field sheet. The project saves the fixed stations, and you enter the handhelds in the workbench.
3. Compare **Direct**, **Repeaters alone**, and **Combined**. Under **Routes**, trace Cedar → Bay → Pier. Pause at 06:05 to predict the effect of disabling Pier.
4. Disable Pier, recalculate links, and rerun the study with the same endpoints and settings. Compare your result with `before.json`, `after.json`, and `restored.json`.

Combined delivery in the filmed example drops from 63.0% to 44.2%. This one-way estimate assumes independent outcomes for distinct directed links and excludes retries, collisions, and traffic.

- [Print the field sheet (PDF)](./files/Field-sheet.pdf)
- [Estimate packet delivery in RidgeCast](../../docs/how-to/analyze-packet-delivery/)
- [Download English captions (VTT)](./files/captions.vtt)
