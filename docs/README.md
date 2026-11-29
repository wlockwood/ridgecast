<p align="center">
  <img src="branding/logo-with-name.png" alt="RidgeCast" width="200">
</p>

# RidgeCast documentation

RidgeCast is a desktop application for planning radio and mesh networks against
terrain, land cover, and other public geospatial data. It can help answer
practical questions such as whether two sites are likely to communicate, where
a radio may provide usable coverage, and how a site failure affects a network.
Terrain and land cover are map data the application uses as inputs to those
predictions. Choose the kind of help that matches what you are doing now.

Open this index from **Help → User Guide** in the desktop app. **Help → Getting
Started** opens the first-network tutorial. **Help → Glossary** explains terms.

Start in **Basic** to place sites, check links, and map coverage. Use the switch
at the top right to open **Advanced** for analysis, Site Finder, and detailed
radio and geodata controls. See [Interface mode](reference/controls-and-shortcuts.md#interface-mode-basic-and-advanced).

## Learn RidgeCast

Start here if this is your first time using RidgeCast.

- [Install and run RidgeCast](how-to/install-and-run.md) - install prerequisites,
  build or launch the desktop app, and verify updates.
- [Visual tour](visual-tour.md) - see the planning workspace, Layers
  drawer, site editor, fade-margin settings, and radio profiles with a sample
  six-site network.
- [Plan your first network](tutorials/plan-your-first-network.md) - use the
  supplied sample to inspect a radio path, map predicted coverage, and check
  whether sites can reach a designated network center. Start here even if you
  have not used radio-planning software before.

## Complete a task

These guides assume that you have launched RidgeCast and want to accomplish a
particular job. If a guide uses an unfamiliar RF or geospatial term, open the
[glossary](glossary.md); the tutorial is the better first stop when you need a
guided tour of the interface.

- [Create and configure a network](how-to/create-and-configure-a-network.md)
- [Navigate and edit on the map](how-to/navigate-and-edit-on-the-map.md)
- [Configure network nodes](how-to/configure-network-nodes.md)
- [Use the in-app companion guides](how-to/use-companion-guides.md)
- [Propose a repeater chain](how-to/plan-a-repeater-chain.md) (Advanced)
- [Import a Radio Mobile network](how-to/import-radio-mobile-network.md)
- [Evaluate a radio link](how-to/evaluate-a-radio-link.md)
- [Generate and export a coverage map](how-to/generate-and-export-coverage.md)
- [Share an interactive map](how-to/share-an-interactive-map.md) with coverage, site details, and link profiles.
- [Share an online network](how-to/share-an-online-network.md), reopen its working file offline, or resolve a sync conflict.
- [Host an online network on Cloudflare](how-to/host-an-online-network.md).
- [Rank nodes by covered population or area](how-to/create-coverage-reports.md)
- [Find and validate a candidate site](how-to/find-and-validate-a-site.md)
- [Benchmark this computer for calculation estimates](how-to/benchmark-this-computer.md)
- [Analyze network resilience](how-to/analyze-network-resilience.md) and export result tables
- [Estimate end-to-end packet delivery probability](how-to/analyze-packet-delivery.md)
- [Use FCC amateur-license data](how-to/use-fcc-amateur-data.md)
- [Work offline and manage cached data](how-to/work-offline-and-manage-caches.md)
- [Register local terrain, surveyed surfaces, and global land cover](how-to/register-local-raster-sources.md)
- [Acquire constrained WorldPop tiles and publish a mirror](how-to/publish-a-worldpop-mirror.md)
- [Import vector overlays and export GIS data](how-to/import-overlays-and-export-gis.md)
- [Drive RidgeCast from an AI assistant](how-to/drive-ridgecast-from-an-ai-assistant.md) - connect an AI assistant via the MCP (Model Context Protocol) server.
- [Troubleshoot RidgeCast](how-to/troubleshoot.md)

## Look something up

Use these reference pages while working in the application.

- [Glossary](glossary.md) - plain-language definitions of RF, geospatial, and RidgeCast terms.
- [Controls and shortcuts](reference/controls-and-shortcuts.md)
- [Display units](reference/display-units.md)
- [Nodes and systems](reference/nodes-and-systems.md)
- [Map views](reference/map-views.md)
- [Link View Settings: controls, defaults, and formulas](reference/link-view-settings.md)
- [Coverage modes](reference/coverage-modes.md)
- [Network-analysis commands](reference/network-analysis.md)
- [Propagation settings](reference/propagation-settings.md)
- [Optional scientific CPU models](reference/scientific-models.md)
- [Co-channel interference scenarios](reference/interference-scenarios.md)
- [Files and interchange formats](reference/files-and-formats.md)
- [Import formats and limits](reference/import-formats.md)
- [Data sources and caches](reference/data-sources-and-caches.md)
- [Data, caching, and mirror details](data-and-caching.md)
- [Editable LiDAR source catalog and JSON schema](reference/lidar-source-catalog.md)
- [Shortnames](reference/shortnames.md)
- [Terrain blocks, circles and profiles](reference/terrain-subtile-access.md)
- [Water sources and mask provenance](reference/water-mask-provenance.md)
- [Model limitations](reference/model-limitations.md)
- [MCP server](reference/mcp-server.md)

## Understand the models

These conceptual guides explain what RidgeCast computes and why.

- [Choosing a propagation model](concepts/propagation-models.md)
- [Clutter, LiDAR, and canopy density](concepts/clutter-and-lidar.md)
- [From transmit power to fade margin](concepts/link-budget-and-noise.md)
- [Coverage maps](concepts/coverage.md)
- [Finding sites](concepts/site-finder.md)
- [Network analysis](concepts/network-analysis.md)
- [Connectivity and construction priorities](concepts/connectivity-priorities.md)
- [Partial link results in network files](concepts/link-result-cache.md)

## Project, benchmarks, and developer docs

Release notes, project governance, internal benchmarks, and contributor architecture records.

- [RidgeCast 0.5.0 release notes](releases/0.5.0.md)
- [RidgeCast 0.4.0 release notes](releases/0.4.0.md)
- [License: GNU GPL version 3](../LICENSE)
- [Contributing](../CONTRIBUTING.md)
- [Security policy](../SECURITY.md)
- [Threat model](security/THREAT_MODEL.md)
- [Performance, optimizations and measured differences](reference/performance.md)
- [Mixed CPU and GPU benchmark experiment](reference/mixed-device-benchmark.md)
- [Mixed-device development-computer results](reference/mixed-device-qualification.md)
- [Fast Site Finder compute benchmark](reference/site-finder-fast-benchmark.md)
- [Propagation model decisions](propagation-model-decisions.md) - engineering rationale and implementation history for maintainers.
- [Concurrency and save-queue architecture](concepts/app-concurrency.md) - save queue, crash recovery, and background-cache patterns for contributors.
- [Collaborative review protocol](review/REVIEW_PROTOCOL.md)
- [Screenshot capture checklist](screenshots/README.md)
