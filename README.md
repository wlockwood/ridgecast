<p align="center">
  <img src="docs/branding/logo-with-name.png" alt="RidgeCast" width="220">
</p>

# RidgeCast

RidgeCast is a native desktop application for planning radio and mesh networks
on a real-world map. Use it to explore whether proposed sites can communicate,
where a radio may provide usable coverage, and how failures affect the rest of
a network. It combines interactive site editing, terrain-aware
propagation, land-cover clutter, coverage maps, FCC amateur-license data,
candidate-site search, network analysis, and GIS interchange in one Rust
application.

It is a planning tool for technically minded users, including people new to RF
planning who are ready to learn the terminology in the tutorial and glossary.

The project is under active development and has not reached a stable 1.0 file
format or modeling API.

Read the [0.6.0 release notes](docs/releases/0.6.0.md) for changes since 0.5.0.

![RidgeCast Basic workspace showing seven proposed mountaintop sites along I-5 on a road map with shaded terrain, with Abernathy Mountain selected and Coverage on the right](docs/screenshots/planning-workspace.png)

The Basic workspace shows seven proposed mountaintop sites along the I-5
corridor between Olympia and the Columbia River Gorge. It uses the Road
basemap with the terrain overlay set to Multiply and illustrative link values.
Explore the workspace, Layers drawer, site editor, radio profiles, and
fade-margin controls in the [visual tour](docs/visual-tour.md).

## Highlights

- Open **File → Starter Scenarios** for three [offline exercises](docs/tutorials/offline-starters.md)
  with synthetic terrain, land cover and multi-radio sites. The desktop
  and CLI include Mountain Mesh, Urban LoRa and Coastal Backhaul.

- Switch between **Basic**, **Advanced**, and **Experimental** in the menu bar
  or **Settings → Application Preferences**. Basic starts with site editing,
  links, and coverage. Advanced adds Network Analysis, Site Finder, FCC Amateur
  Licenses, LiDAR surfaces, and full RF and geodata controls. Experimental adds
  tools such as traffic simulation, route coverage, and adaptive coverage range.
  See [interface modes](docs/reference/controls-and-shortcuts.md#interface-mode-basic-advanced-and-experimental).

- Keep sites and details in the left Network navigator, coverage assumptions and
  results in the right Coverage workbench, and map styling in a pinnable Layers
  drawer. See [planning workspace controls](docs/reference/controls-and-shortcuts.md#planning-workspace).
  Floating dialogs fit their contents before scrolling; their width stays adjustable.

- Use [Edit → Find…](docs/how-to/navigate-and-edit-on-the-map.md#find-locations-nodes-peaks-counties-and-licenses)
  to locate project sites, coordinates, addresses, FCC callsigns, U.S. counties,
  and summits from the bundled offline U.S. summit catalog. Choose a search
  scope or let RidgeCast pick one from the query.

- Open [companion guides](docs/how-to/use-companion-guides.md) from workspace
  panels and substantial tools for workflow help and model limits. New tool
  guides are on demand, with independent optional auto-show preferences.

- Register checked WGS84 bare-earth DEMs, aligned DSM/DTM surveys, and bounded
  ESA WorldCover or CLCplus categorical crops; prepare an explicit offline calculation task
  with disk-backed source readiness. See [local sources](docs/how-to/register-local-raster-sources.md).
- Download land cover on demand using NLCD in the United States, ESA
  WorldCover elsewhere or for missing pixels, and Canada's 2020 land-cover
  map and a coarse MODIS fallback in the high Arctic. Optional GEDTM30 modeled ground
  covers much of the world; measured-surface providers include parts of Canada,
  Mexico, England, Wales, the Netherlands, and Japan. Actual survey coverage varies. See
  [regional land-cover sources](docs/reference/regional-land-cover-sources.md)
  and the [LiDAR catalog](docs/reference/lidar-source-catalog.md).
- Exchange [portable coverage archives](docs/reference/files-and-formats.md#portable-coverage)
  between desktop and MCP. Inspect individual paths and missing directions
  without replacing a map. Older or mismatched results stay historical.

- Place, edit, import, and organize radio nodes with reusable system profiles,
  multi-membership **node groups** (custom names, optional color badges, list
  filtering and collapsible group sections, batch enable/disable and show/hide,
  and group assignment across bulk imports and network merges),
  site-specific RF and antenna overrides, target aiming, concentric range circles,
  bulk editing, and an integrated [Node Editor Companion Guide](docs/how-to/configure-network-nodes.md).
- [Refresh a local inventory](docs/how-to/configure-network-nodes.md#refresh-a-local-inventory)
  by source and external ID. Review renamed or moved sites while keeping
  their group memberships, antenna targets and local attributes.
- Create or publish an operator-hosted [online network](docs/how-to/share-an-online-network.md).
  Reopen its working file offline, check for host updates, and
  [merge independent edits to the same site](docs/how-to/share-an-online-network.md#handle-a-sync-conflict).
  Preview local imports and updates while keeping the
  same invitation links. Coverage runs locally.
- Save project files explicitly, see unsaved changes in the title and status
  bar, and recover unsaved work from separate per-document snapshots. Protect
  edits when opening, replacing, or closing a document; see
  [saving and recovery](docs/how-to/create-and-configure-a-network.md#save-and-recover-your-work).
- Save and resume [partial link calculations](docs/concepts/link-result-cache.md),
  preserving below-margin results and pruning decisions separately from unknown pairs.
- Preserve authored vector layers and undo coverage-control edits. Share
  [portable project bundles](docs/reference/files-and-formats.md#portable-project-bundles)
  with referenced overlays and explicit model assumptions.
- Choose metric or US customary display units; planning controls show the
  equivalent in parentheses. See [Display units](docs/reference/display-units.md).
- [Interactive main viewport](docs/how-to/navigate-and-edit-on-the-map.md) with
  site placement and distance measurement in both 2D and 3D. Inspect terrain,
  cached LiDAR surfaces, antenna sites,
  links, and RF coverage. Drape obstruction heights on bare earth or raise
  the surface to show trees and buildings. Compare a straight chord with the
  [profile ray and first Fresnel zone](docs/how-to/evaluate-a-radio-link.md#inspect-clearance-in-3d).
  [Map line of sight from a point](docs/how-to/inspect-a-viewshed.md),
  inspect the 360° horizon and export a GeoTIFF or PNG. Where LiDAR has gaps,
  [try OpenStreetMap roof heights](docs/how-to/inspect-a-viewshed.md#try-estimated-building-heights)
  in a viewshed or detailed link profile.
  The 2D tools include Shift-drag node repositioning,
  freeform lasso, and a Multi-Point Ruler with elevation profiles. Both views
  share the Layers drawer and Companion Guide.
- [Reuse measured antenna patterns](docs/reference/nodes-and-systems.md#optional-vertical-response-and-measured-cuts)
  from CSV, Planet MSI/PLN, Radio Mobile ANT or NSMA ADF files. See sidelobes
  and nulls around the selected station and use the cuts in RF predictions.
- Keep selected-node links above other links and customize each link view's
  colors and mode-specific filters in [Link View Settings](docs/reference/link-view-settings.md),
  with an on-demand Guide, live examples, and documented scoring formulas.
  Fortuity defaults to 1–500 miles with at least 0 dB fade margin.
- Shortlist [connectivity opportunities](docs/concepts/connectivity-priorities.md)
  with cycle-safe Connectivity Potential link colors and Harmonic Connectivity
  node colors/list sorting, calculated in the background.
- Inspect [Link Profile](docs/how-to/evaluate-a-radio-link.md) with persistent line/class legends, A/B mounting references, retained directional budgets and source details, sample selection, and previewed undoable finite-step height proposals.
- Compare the original link with a [co-channel interference scenario](docs/reference/interference-scenarios.md) at either receiver using up to 64 named transmitters.
- Evaluate directional links with terrain profiles, Fresnel clearance,
  persistent network results that reuse unchanged terrain/LiDAR evaluations,
  automated antenna height solving (to achieve ≥60% Fresnel clearance or a
  target fade margin), Longley–Rice/ITM or P.1812-inspired terrain-diffraction
  path loss, link budgets, modeled noise floors, and optional measured LiDAR
  surfaces, with cancellable background preparation and visible measured,
  partial, or categorical status for individual profiles and height solves.
  Default ITM network solves pre-screen candidate links using both endpoint
  elevations and a 50 m allowance above each actual antenna mounting height.
  LiDAR corridor downloads also pass bare-earth ITM screening in both directions
  at the final solve's terrain spacing; uncertain terrain and surface mounts
  retain their requests. See [LiDAR preparation](docs/concepts/clutter-and-lidar.md#4-getting-lidar-from-a-national-archive-onto-one-link).
  [LiDAR ground policies](docs/concepts/clutter-and-lidar.md#choosing-how-much-ground-evidence-to-require)
  retain observed/inferred support, offer conservative categorical fallback,
  and preserve an explicit legacy minimum-return estimator.
  Configure LiDAR scopes and extraction settings in **Terrain & Geodata Settings**.
  Use state/province providers first with national fallback through the
  [editable LiDAR catalog](docs/reference/lidar-source-catalog.md), or select one
  provider explicitly. Named regional and national lists separate dataset choices
  from advanced equivalent delivery endpoints for EPT/COPC/LAS point clouds and
  numerical surface rasters.
  STAC and state-service discovery preserve survey
  identity and matching ground references; shared point payloads and prepared
  clutter crops are cached across links and subsequent network loads.
  Indexed local storage accounting, individual tile progress and bounded provider
  retries keep [LiDAR retrieval observable](docs/data-and-caching.md#8-the-downloads-window).
  [LiDAR preparation](docs/reference/performance.md#stream-and-overlap-lidar-builds-within-a-memory-budget)
  shares all available CPU workers and sizes concurrent jobs and decode blocks to the configured RAM allowance.
- [Optimize multiple new sites](docs/how-to/optimize-network-sites.md) for coverage, cost and single-site resilience with cached pin and ban comparisons.
- [Group independent radios at a tower](docs/reference/nodes-and-systems.md#radios-at-the-same-site)
  and [preview a channel and tone plan](docs/reference/network-analysis.md#channel-and-tone-planning)
  in Advanced mode, CLI or MCP.
- [Coordinate repeaters](docs/how-to/coordinate-repeaters.md) with system or
  site records, co-channel overlap checks and CHIRP CSV export.
- [Estimate LoRa airtime and route delay](docs/reference/radio-checks.md),
  compare hop limits and channel use, and screen peak EIRP, ERP and duty
  cycle against selected US and EU rules. These checks are advisory.
- [Simulate traffic through MCP](docs/reference/mcp-server.md#traffic-simulation)
  to compare on-time delivery with the same messages and seeds. These offline
  experiments use synthetic received powers and independent protocol models.
- Configure explicit ITM ground/climate/polarization and confidence/reliability
  targets; apply optional vertical RF taper or import measured separable antenna
  cuts. See [Antenna responses](docs/reference/nodes-and-systems.md#optional-vertical-response-and-measured-cuts).
- Select the separately validated complete outdoor P.1812-7 CPU backend with
  explicit environmental inputs; prepare offline P.372 atmospheric noise at
  20–30 MHz and run named co-channel SINR scenarios through MCP. See
  [scientific model contracts](docs/reference/scientific-models.md).
- Estimate each site's noise floor from land cover and population: unintentional
  man-made noise (ITU-R P.372), plus tunable in-band traffic seeds and adjacent-band
  receiver desense on shared ISM bands. Override any of it with a measured noise floor.
- [Estimate microwave rain fade and gas loss](docs/how-to/evaluate-a-radio-link.md#allow-for-microwave-weather)
  against a target annual availability using a local rainfall grid or an entered rate.
- [Compare a CSV or GPX drive test](docs/how-to/compare-field-logs.md) with cached
  predictions, map residuals and save an undoable correction per radio system.
- [Review Field Evidence](docs/how-to/compare-waev-observations.md#review-field-evidence)
  from a local CSV or Waev recording, confirm station identities without editing
  radios and preview a pseudonymized station summary before exporting.
- [Test a receiver adjustment](docs/how-to/validate-field-observations.md)
  on unseen links, other peer sites or later days before using it in a local preview.
- [Compare Waev observations (experimental)](docs/how-to/compare-waev-observations.md) with
  predicted directional signal levels and modeled or effective receiver noise floors,
  match stations by public key or review nearby pairs together, add missing nodes,
  and jointly estimate mounting height, transmit power, and antenna gain
  from measured links. Review the range of plausible heights and apply selected
  estimates as undoable node overrides.
- Generate multi-node TX, RX, or same-site two-way coverage using CPU calculations or a GPU-assisted
  interactive approximation with measured-pattern lookup and CPU ridge refinement, with a cell-radius slider sized to the evaluation range,
  with configurable fade-margin thresholds and a
  choice of smooth colors or distinct quality bands. Plan required data across
  the evaluation footprint and calculate ready nodes while other downloads
  continue, with progress that distinguishes data waits from calculations.
  Group sites sharing terrain tiles and bound preparation ahead of calculations
  to reduce cache churn on large selections.
  [Decode terrain blocks as needed](docs/reference/terrain-subtile-access.md),
  with bounded circle/corridor preparation and complete sampled path profiles.
- Compare a transmitter's coverage at different antenna heights, show gained
  and lost areas, chart area, population and link counts by height, or export an
  animated GIF or an interactive, self-contained web page that tracks them.
- Restore saved coverage selections across sessions and reuse completed per-node
  calculations from a configurable disk cache.
- [Find candidate radio sites](docs/how-to/find-and-validate-a-site.md), scoring
  by geographic coverage, population density, or direct coverage to selected
  target points and network nodes (with balanced, minimum, average, or usable-sum
  aggregation and optional minimum fade-margin filtering), optionally
  skipping ground your network already covers so sites rank by the coverage they
  would add; refine promising cells, compare added coverage, check and load
  population data, freeze explicit transmitter/receiver assumptions, inspect
  sampled origins, and export ranked CSV/GeoJSON with original scan provenance.
  The responsive workbench includes live jealousy/distance controls, score math
  hovers, cached regional water eligibility and a dismissible Companion Guide.
  Scans reuse decoded source caches and retain frozen inputs for refinement.
- [Benchmark this computer](docs/how-to/benchmark-this-computer.md) in about a
  minute. The benchmark measures Coverage, Site Finder and complete LiDAR
  preparation using local test data and saves the measurements for this setup.
  See [performance and optimization](docs/reference/performance.md) for measured
  differences and how caching, CPU concurrency and GPU compute improve throughput.
  New systems start at 62.5 kHz; Pocket Node provides a common 0 dBi,
  1 m AGL, 22 dBm reference receiver.
- [Propose a bounded repeater chain](docs/how-to/plan-a-repeater-chain.md) between two selected nodes using a generated corridor or supplied sites/markers, explicit placement exclusions, and bidirectional RF checks; preview sites before adding them.
- Analyze backbone reachability, critical nodes, N-1 failures,
  [shared power and tower outages](docs/how-to/analyze-network-resilience.md#test-a-shared-power-or-tower-outage), best and
  [independent routes](docs/concepts/network-analysis.md#8-is-the-redundancy-real),
  service impact, and multi-hop throughput scenarios.
- [Compare a baseline, singles and pairs](docs/reference/network-analysis.md#compare-builds)
  across up to ten willing hosts by cells, residents or facilities gained.
  Inspect service changes on the map without editing the network.
  [Test which assumptions reverse the choice](docs/concepts/connectivity-priorities.md#test-which-assumptions-reverse-a-choice)
  between two sites or two shortlisted pairs.
- Measure [service inside imported polygons](docs/reference/network-analysis.md#polygon-service-area)
  with clipped cell areas, population estimates and facility counts.
- Estimate three-stage [end-to-end packet delivery probability](docs/how-to/analyze-packet-delivery.md)
  from any map point (with configurable TX radio hardware) or existing node across
  all repeater hexels, to a specific target point, or across a drawn map circle.
- [Simulate timed traffic](docs/how-to/analyze-packet-delivery.md#traffic-simulation)
  on the open network using project radios and terrain. Pick endpoints on
  the map, inspect individual messages and compare changes against a baseline.
  The modem and forwarding models are experimental. It is available in
  [Experimental mode](docs/reference/controls-and-shortcuts.md#interface-mode-basic-advanced-and-experimental).
- Save named analysis assumption profiles, channel/radio plans, directed PHY
  rates and explicit delays; report named critical-facility service and rank
  proposed nodes by independently evaluated resilience, route and facility gains.
  [Solve service coverage together](docs/reference/network-analysis.md#solve-service-coverage-together)
  while keeping your map selection and [analysis assumptions](docs/reference/network-analysis.md#assumptions).
- Download and query the FCC ULS amateur catalog locally, geocode nearby records,
  and create planning nodes from license entries or single coordinates.
- Bulk-add fully configured nodes from pasted spreadsheets, logs, JSON, or coordinate
  lists using **Table Columns**, `$tag` templates, or full regular expressions with
  named or positional capture groups.
  See [bulk-add tags, regex, and table columns](docs/reference/controls-and-shortcuts.md#bulk-add-tags).
- Merge one saved RidgeCast network into another, or import Radio Mobile
  networks and coverage, configured JSON node sources, and KML, KMZ, GeoJSON, or
  GPX vector overlays. [Choose a track, planned route, or individual segment](docs/how-to/import-overlays-and-export-gis.md#choose-route-lines)
  without drawing across gaps in a recording.
- [Measure two-way coverage along an imported line or planned drive](docs/how-to/import-overlays-and-export-gis.md#find-a-service-gap-along-a-route). Plan a drive offline with a regional OpenStreetMap extract, or request online directions.
  Route coverage is available in Experimental mode.
  Set a start, destination, and optional midpoints to get driving directions,
  then measure the route and zoom to the longest confirmed coverage gap.
- [Share an interactive HTML map](docs/how-to/share-an-interactive-map.md)
  with coverage, clickable sites, and link profiles. Choose **Coverage only**
  to share coverage bands without site records, with remote tiles off by default.
- Export nodes, calculated links, coverage, and overlays as CSV, KML/KMZ,
  GeoJSON, GeoTIFF, PNG, or JSON as appropriate. Share a small browser map with
  a [geojson.io link](docs/how-to/import-overlays-and-export-gis.md#share-a-geojsonio-link),
  with optional shortening through `go.ridgecast.org`.
  A coverage image can be
  framed with one click using Fit to Selection Range or Fit to Visible Coverage, saved to disk or
  copied directly to the clipboard, and can carry a legend captioning each site
  with the radio and antenna parameters you choose, laid out as one box or as
  per-site callouts and placed automatically where it hides the least coverage.
  The legend can also report how much land area and population the coverage
  reaches, as a whole-image stats card, per site, or both.
- [Drive the engine from an AI assistant](docs/how-to/drive-ridgecast-from-an-ai-assistant.md)
  through the MCP executable included beside the desktop in Windows release packages: query terrain, evaluate links, check the signal at an
  address, search for candidate sites, and propose repeater chains without a window.
- Ask an assistant for [whole-network coverage maps](docs/reference/mcp-server.md#coverage-maps)
  as pictures, Google Earth overlays or interactive web pages.
- Cache terrain, land cover, LiDAR, population, FCC, geocoding, basemap, and
  calculation data for reuse and offline work. Select a geographic region to
  prefetch terrain and land cover and inspect its cache availability before
  disconnecting.
  Automatically size decoded terrain and surface retention from system RAM,
  or choose a manual budget in Terrain & Geodata Settings.
  Network link workers honor that allowance and share validated decoded terrain
  with the map to avoid decoding the same cached raster again.
  Test individual terrain and population sources in Mirror Preferences with
  fresh sample downloads that stop after the first valid raster.
- Show the basemap through oceans and lakes in the terrain overlay, using
  regional OpenStreetMap water polygons cached for offline reuse, with a bundled
  worldwide display fallback while preserving land below sea level.
  See [Terrain overlay and water](docs/reference/controls-and-shortcuts.md#terrain-overlay-and-water).
- [Sample four layers](docs/reference/data-sources-and-caches.md#sample-four-layers)
  across an offline area to see which sources supplied terrain, land cover,
  LiDAR and population and where country data may be missing.
- Estimate population using WorldPop 2020 UN-adjusted constrained country tiles.
  [Acquire tiles and publish a mirror](docs/how-to/publish-a-worldpop-mirror.md)
  with `tools/Download-WorldPop2020.ps1`, `tools/Upload-CloudflareR2.ps1`, or
  `tools/Publish-WorldPopRelease.ps1`, or let RidgeCast download them on demand.
- [Create coverage reports](docs/how-to/create-coverage-reports.md) that rank
  nodes by area or estimated population, with editable headings and printable
  HTML export.

## Documentation

Use the [1.0 file contracts](docs/reference/files-and-formats.md#version-10-interchange)
and [Python bindings](docs/how-to/python-planning.md) for offline notebooks,
RF calculations and network optimization.

- **New user:** [Plan your first network](docs/tutorials/plan-your-first-network.md)
  with sample data included in the source checkout and Windows documentation packages.
- **Find radio sites:** [Find and validate candidate sites](docs/how-to/find-and-validate-a-site.md)
  with Site Finder's full-quality CPU scan or its approximate fast scan across
  CPU workers and available GPUs. [Screen placements](docs/how-to/find-and-validate-a-site.md#placement-constraints)
  by willing hosts, permitted and excluded ground, access, slope, height and
  budget. [Verify pinned finalists](docs/how-to/find-and-validate-a-site.md#verify-pinned-finalists)
  with independent Full CPU calculations for the baseline, single sites and pairs.
  [Save named alternatives](docs/how-to/create-and-configure-a-network.md#save-and-review-build-alternatives),
  export the decision and apply reviewed changes in one undoable step.
  Read [how Site Finder scores ground](docs/concepts/site-finder.md).
- **Complete a task:** Browse the [how-to guides](docs/README.md#complete-a-task).
- **Look up a control or format:** Browse the
  [reference pages](docs/README.md#look-something-up).
- **Understand the models:** Read the
  [conceptual guides](docs/concepts/README.md).
- **All documentation:** Start at the [documentation home](docs/README.md).

## Build and run

Windows [releases](https://github.com/wlockwood/ridgecast/releases) can provide portable ZIPs and per-user installers containing
desktop, MCP, CLI and offline documentation. Use **Help → Check for Updates** to
look for releases on demand. In-app installation requires a signed update and
a trusted key pinned into the build. See [package installation and updates](docs/how-to/install-and-run.md).

Building from source requires Rust 1.95 or
newer, Git, a C++17 compiler, libclang for generating the bundled LERC decoder
bindings, and a desktop graphics environment with WebGPU
support.

First download or clone this repository, then open a terminal in its top-level
directory (the directory containing `Cargo.toml`). Run:

```bash
cargo run --release
```

This command launches the desktop application.
For terminal and script use, [ridgecast-cli](docs/reference/command-line.md)
solves links, computes coverage, ranks sites, analyzes routes, exports GIS
files and prepares offline data. Try
`cargo run --release --locked -p ridgecast-cli -- --help`.
To build and run the MCP server
from source, follow [the assistant setup guide](docs/how-to/drive-ridgecast-from-an-ai-assistant.md).
The first build compiles the Rust application and bundled C++ propagation and
decoding code. No API keys are required for the built-in public data sources.
Internet access is needed when required data is not already cached.

See [Install and run RidgeCast](docs/how-to/install-and-run.md) for
platform prerequisites and troubleshooting.

## Project status and safety

RidgeCast is best suited to technical users who are comfortable validating RF
assumptions and managing downloaded geospatial data. Its output is a planning
aid, not a substitute for a field survey, regulatory review, safety analysis, or
coordinated frequency plan.

Terrain, land cover, public records, propagation models, antenna approximations,
and environmental-noise estimates all have important limitations. Read the
[model limitations](docs/reference/model-limitations.md) before relying on a
plan, and validate regulatory or safety-critical predictions independently.

Downloaded or queried data may disclose the geographic area being studied to
the selected public providers. **Work Offline** prevents new data requests,
including address geocoding, and keeps cached data available. Requests already
sent can finish. Links and exported maps opened in a browser follow the
browser's settings. Review the data in shared maps before distributing them.
See [Data sources and caches](docs/reference/data-sources-and-caches.md)
for providers, storage locations, privacy behavior, and cache policy, and the
[security policy](SECURITY.md) for shared maps and private reporting.

## Development

Run the standard checks before submitting a change:

```bash
cargo check --workspace --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
pwsh -File tools/check-doc-links.ps1
```

Some tests download public terrain data and may be skipped in offline or
restricted environments as described in [CONTRIBUTING.md](CONTRIBUTING.md).

Repository layout:

```text
src/app/             Application state, actions, persistence, and egui windows
crates/ridgecast-engine/src/
  engine/            Propagation, terrain, land cover, LiDAR, and Site Finder
  graph/             Network models, routing, and Radio Mobile import
  headless/          Sessions and analysis for automation
src/map/             Basemap and raster-overlay rendering
cpp/                 Bundled C++ ITM implementation and CXX wrapper
crates/ridgecast-cli/  Command-line planning and file export
crates/ridgecast-mcp/  MCP server and transport
crates/ridgecast-mcp-launcher/  Builds the MCP server from source and reports progress
docs/                User, model, security, and project documentation
example-rm-imports/  Small Radio Mobile import examples
example-seattlenet.yaml  Sample network for the first-network tutorial
packaging/           Release scripts and Windows installer configuration
resources/sources/   Source catalogs, schemas, and provenance
website/             Public documentation and download site
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for contribution expectations,
[SECURITY.md](SECURITY.md) for vulnerability reporting, and
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for bundled component provenance
and terms.

## License

Copyright (c) 2026 wlockwood. RidgeCast is free and open-source software under
the **GNU General Public License, version 3 only** (`GPL-3.0-only`); see
[LICENSE](LICENSE). You may use, modify, and redistribute it, including
commercially, under those terms. Distributed derivative applications must
remain under GPLv3 and provide their corresponding source. RidgeCast comes
without warranty.

Source: [wlockwood/ridgecast](https://github.com/wlockwood/ridgecast).
Bundled third-party components and data retain their own licenses and notices;
see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Downloaded datasets are
governed by their providers' terms.
