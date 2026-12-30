# Direct dependencies

This guide is for readers who want to understand the outside software RidgeCast
builds on. A **direct dependency** is a component the project explicitly selects
or incorporates; dependencies brought in only by those components are not
listed. Each entry describes the component, a general use, and a concrete example.

The inventory covers the Rust workspace, website and online host manifests,
including build, test and platform-specific dependencies. The desktop, CLI
and automation server use the local `ridgecast-engine` library. Both headless
programs can build independently of the desktop. Version requirements are in the manifests and resolved
versions are in `Cargo.lock`, `website/package-lock.json`, and
`online-host/package-lock.json`. For licenses and bundled data, see the
[third-party notices](../../THIRD_PARTY_NOTICES.md); data services and datasets
are described in [Data sources and caches](data-sources-and-caches.md).

The desktop application is declared in the root `Cargo.toml`. The shared
engine and CLI have their own manifests in `crates/ridgecast-engine` and
`crates/ridgecast-cli`. The automation
server, which lets an AI assistant use RidgeCast's planning tools, is declared
in `crates/ridgecast-mcp/Cargo.toml`. The online host stores and synchronizes
shared online networks and is declared in `online-host/package.json`. The
documentation website is declared in `website/package.json`. The examples
below illustrate uses rather than listing every use of each component.

## Directly incorporated software

- **MapLibre GL JS** renders interactive maps in browsers. RidgeCast embeds it
  in exported HTML maps; for example, it draws a map that a recipient can pan
  and zoom. [Project](https://maplibre.org/maplibre-gl-js/) ·
  [Documentation](https://maplibre.org/maplibre-gl-js/docs/).
- **NTIA Irregular Terrain Model (ITM)** predicts radio propagation over
  irregular terrain. RidgeCast adapts its C++ implementation for propagation
  calculations; for example, it can estimate loss along a terrain profile
  between two sites. [Project](https://github.com/NTIA/itm) ·
  [Documentation](https://github.com/NTIA/itm/blob/master/README.md).
- **CRC-COVLIB** implements radio coverage prediction models. RidgeCast
  incorporates its outdoor P.1812 implementation; for example, the complete
  P.1812 model evaluates a path using its terrain profile.
  [Project](https://github.com/ic-crc/crc-covlib) ·
  [Documentation](https://github.com/ic-crc/crc-covlib/blob/main/README.md).
- **ITU-R-HF P.372 software** provides radio-noise prediction methods and
  coefficients. RidgeCast incorporates atmospheric coefficients and a Rust
  adaptation; for example, it estimates atmospheric noise for the applicable
  radio settings. [Project](https://github.com/ITU-R-Study-Group-3/ITU-R-HF) ·
  [Documentation](https://github.com/ITU-R-Study-Group-3/ITU-R-HF/blob/master/README.md).

## Rust packages

These packages are declared directly by the desktop application or automation server. The desktop manifest declares all except `rmcp` and `schemars`, which are specific to the automation server. Both manifests declare `anyhow`, `serde`, `serde_json`, and `tokio`. `cxx-build` and `winresource` are build dependencies; `windows-sys`, `security-framework`, and `winresource` apply only on their respective platforms. The 7z encoder is also enabled for tests.

- **anyhow** — Adds context to errors; the automation server uses it to report failures. [Project](https://crates.io/crates/anyhow) · [Documentation](https://docs.rs/anyhow).
- **arboard** — Accesses the system clipboard; RidgeCast copies coverage images with it. [Project](https://crates.io/crates/arboard) · [Documentation](https://docs.rs/arboard).
- **base64** — Encodes binary data as text; RidgeCast uses it when creating GeoJSON links. [Project](https://crates.io/crates/base64) · [Documentation](https://docs.rs/base64).
- **bytemuck** — Converts plain data to bytes; RidgeCast prepares GPU buffers with it. [Project](https://crates.io/crates/bytemuck) · [Documentation](https://docs.rs/bytemuck).
- **cacache** — Stores content by digest. RidgeCast checks cached basemap tile metadata before opening a response. [Project](https://crates.io/crates/cacache) · [Documentation](https://docs.rs/cacache).
- **crs-definitions** — Provides coordinate reference system definitions; RidgeCast looks up remote LiDAR coordinate systems with it. [Project](https://crates.io/crates/crs-definitions) · [Documentation](https://docs.rs/crs-definitions).
- **csv** — Reads and writes comma-separated tables; RidgeCast imports amateur radio data with it. [Project](https://crates.io/crates/csv) · [Documentation](https://docs.rs/csv).
- **cxx-build** — Builds Rust/C++ bridges; the build script compiles native propagation bindings with it. [Project](https://crates.io/crates/cxx-build) · [Documentation](https://docs.rs/cxx-build).
- **cxx** — Connects Rust and C++; RidgeCast calls the native ITM propagation model through it. [Project](https://crates.io/crates/cxx) · [Documentation](https://docs.rs/cxx).
- **directories** — Finds operating-system-specific application folders; RidgeCast locates its data cache with it. [Project](https://crates.io/crates/directories) · [Documentation](https://docs.rs/directories).
- **dunce** — Normalizes filesystem paths. RidgeCast uses it to match network documents on Windows. [Project](https://crates.io/crates/dunce) · [Documentation](https://docs.rs/dunce).
- **eframe** — Provides a desktop application framework; RidgeCast creates its main window with it. [Project](https://crates.io/crates/eframe) · [Documentation](https://docs.rs/eframe).
- **egui_plot** — Draws interactive plots; RidgeCast displays link elevation profiles with it. [Project](https://crates.io/crates/egui_plot) · [Documentation](https://docs.rs/egui_plot).
- **egui** — Provides immediate-mode interface controls; RidgeCast builds its settings and buttons with it. [Project](https://crates.io/crates/egui) · [Documentation](https://docs.rs/egui).
- **flate2** — Handles DEFLATE compression; RidgeCast expands bundled water data with it. [Project](https://crates.io/crates/flate2) · [Documentation](https://docs.rs/flate2).
- **geo-types** — Provides geometry types. Shared link profiles use its points for longitude and latitude. [Project](https://crates.io/crates/geo-types) · [Documentation](https://docs.rs/geo-types).
- **http** — Represents requests and headers used for basemap cache policy. [Project](https://crates.io/crates/http) · [Documentation](https://docs.rs/http).
- **http-cache** — Manages HTTP response storage for cached basemap tiles. [Project](https://crates.io/crates/http-cache) · [Documentation](https://docs.rs/http-cache).
- **http-cache-semantics** — Interprets HTTP freshness rules for reusing a cached map response. [Project](https://crates.io/crates/http-cache-semantics) · [Documentation](https://docs.rs/http-cache-semantics).
- **httpdate** — Parses and formats HTTP dates; RidgeCast interprets LiDAR server responses with it. [Project](https://crates.io/crates/httpdate) · [Documentation](https://docs.rs/httpdate).
- **image** — Reads and writes image formats; RidgeCast decodes map imagery with it. [Project](https://crates.io/crates/image) · [Documentation](https://docs.rs/image).
- **las** — Reads LAS and LAZ point-cloud files; RidgeCast processes LiDAR data with it. [Project](https://crates.io/crates/las) · [Documentation](https://docs.rs/las).
- **laz** — Handles LAZ point-cloud compression; RidgeCast processes compressed LiDAR data with it. [Project](https://crates.io/crates/laz) · [Documentation](https://docs.rs/laz).
- **lerc** — Decodes LERC-compressed raster data; RidgeCast reads remote LiDAR rasters with it. [Project](https://crates.io/crates/lerc) · [Documentation](https://docs.rs/lerc).
- **lru** — Keeps a bounded cache of recently used items; RidgeCast caches terrain data with it. [Project](https://crates.io/crates/lru) · [Documentation](https://docs.rs/lru).
- **petgraph** — Provides graph data structures and algorithms; RidgeCast analyzes network routes with it. [Project](https://crates.io/crates/petgraph) · [Documentation](https://docs.rs/petgraph).
- **pollster** — Waits for asynchronous operations; RidgeCast uses it during GPU initialization. [Project](https://crates.io/crates/pollster) · [Documentation](https://docs.rs/pollster).
- **proj4rs** — Transforms coordinates between map systems; RidgeCast transforms remote LiDAR coordinates with it. [Project](https://crates.io/crates/proj4rs) · [Documentation](https://docs.rs/proj4rs).
- **quick-xml** — Reads XML events for GPX field measurements and their extensions. [Project](https://crates.io/crates/quick-xml) · [Documentation](https://docs.rs/quick-xml).
- **rayon** — Runs computations in parallel; RidgeCast distributes analysis work across CPU cores with it. [Project](https://crates.io/crates/rayon) · [Documentation](https://docs.rs/rayon).
- **regex** — Matches text patterns; RidgeCast parses bulk node input with it. [Project](https://crates.io/crates/regex) · [Documentation](https://docs.rs/regex).
- **reqwest** — Makes HTTP requests; RidgeCast downloads LiDAR data with it. [Project](https://crates.io/crates/reqwest) · [Documentation](https://docs.rs/reqwest).
- **rfd** — Opens native file dialogs; RidgeCast uses it to choose a coverage export destination. [Project](https://crates.io/crates/rfd) · [Documentation](https://docs.rs/rfd).
- **ring** — Provides cryptographic operations; RidgeCast verifies release signatures with it. [Project](https://crates.io/crates/ring) · [Documentation](https://docs.rs/ring).
- **rmcp** — Implements the Model Context Protocol; the automation server exposes RidgeCast tools through it. [Project](https://crates.io/crates/rmcp) · [Documentation](https://docs.rs/rmcp).
- **rusqlite** — Accesses SQLite databases; RidgeCast maintains disk cache indexes with it. [Project](https://crates.io/crates/rusqlite) · [Documentation](https://docs.rs/rusqlite).
- **schemars** — Generates JSON schemas describing data; the automation server describes tool parameters with it. [Project](https://crates.io/crates/schemars) · [Documentation](https://docs.rs/schemars).
- **security-framework** — Provides Apple security API bindings; RidgeCast accesses macOS credentials with it. [Project](https://crates.io/crates/security-framework) · [Documentation](https://docs.rs/security-framework).
- **semver** — Parses and compares software versions; RidgeCast checks for updates with it. [Project](https://crates.io/crates/semver) · [Documentation](https://docs.rs/semver).
- **serde_json** — Reads and writes JSON; the automation server exchanges JSON messages with it. [Project](https://crates.io/crates/serde_json) · [Documentation](https://docs.rs/serde_json).
- **serde_yaml** — Reads and writes YAML; RidgeCast loads network files with it. [Project](https://crates.io/crates/serde_yaml) · [Documentation](https://docs.rs/serde_yaml).
- **serde** — Converts Rust data structures to and from stored formats; RidgeCast serializes project settings with it. [Project](https://crates.io/crates/serde) · [Documentation](https://docs.rs/serde).
- **sevenz-rust2** — Reads 7z archives; RidgeCast extracts mirror archives, and tests also use its encoder for fixtures. [Project](https://crates.io/crates/sevenz-rust2) · [Documentation](https://docs.rs/sevenz-rust2).
- **sha2** — Computes SHA-2 hashes; RidgeCast creates coverage cache identifiers with it. [Project](https://crates.io/crates/sha2) · [Documentation](https://docs.rs/sha2).
- **tempfile** — Creates temporary files and directories; RidgeCast stages configuration files with it. [Project](https://crates.io/crates/tempfile) · [Documentation](https://docs.rs/tempfile).
- **tiff** — Reads TIFF raster images; RidgeCast loads terrain rasters with it. [Project](https://crates.io/crates/tiff) · [Documentation](https://docs.rs/tiff).
- **tokio** — Provides an asynchronous runtime; the automation server runs its input and output on it. [Project](https://crates.io/crates/tokio) · [Documentation](https://docs.rs/tokio).
- **unicode-normalization** — Normalizes Unicode text; RidgeCast processes node shortnames with it. [Project](https://crates.io/crates/unicode-normalization) · [Documentation](https://docs.rs/unicode-normalization).
- **unicode-segmentation** — Splits text into user-perceived characters; RidgeCast measures shortname length with it. [Project](https://crates.io/crates/unicode-segmentation) · [Documentation](https://docs.rs/unicode-segmentation).
- **walkers** — Provides map widgets; RidgeCast displays its interactive map with it. [Project](https://crates.io/crates/walkers) · [Documentation](https://docs.rs/walkers).
- **weezl** — Handles LZW compression; RidgeCast decodes compressed GeoTIFF data with it. [Project](https://crates.io/crates/weezl) · [Documentation](https://docs.rs/weezl).
- **wgpu** — Provides access to graphics hardware; RidgeCast uses it for GPU-accelerated computations. [Project](https://crates.io/crates/wgpu) · [Documentation](https://docs.rs/wgpu).
- **windows-sys** — Provides Windows system API bindings; RidgeCast accesses the Windows credential store with it. [Project](https://crates.io/crates/windows-sys) · [Documentation](https://docs.rs/windows-sys).
- **winresource** — Adds resources to Windows executables at build time; RidgeCast embeds its application icon with it. [Project](https://crates.io/crates/winresource) · [Documentation](https://docs.rs/winresource).
- **zeroize** — Clears sensitive values from memory; RidgeCast uses it for credentials. [Project](https://crates.io/crates/zeroize) · [Documentation](https://docs.rs/zeroize).
- **zip** — Reads and writes ZIP archives; RidgeCast handles geographic data archives with it. [Project](https://crates.io/crates/zip) · [Documentation](https://docs.rs/zip).
- **zstd** — Compresses and decompresses data; RidgeCast stores cached terrain rasters with it. [Project](https://crates.io/crates/zstd) · [Documentation](https://docs.rs/zstd).

## Website dependencies

The documentation website declares these packages in `website/package.json`; its lockfile records resolved versions. Development packages help build or check the site.

| Dependency | What it does and how RidgeCast uses it | Links |
| --- | --- | --- |
| @astrojs/starlight | Provides a documentation site built on Astro. RidgeCast uses its layout and navigation; for example, `astro.config.mjs` configures its sidebar and custom header. | [Project](https://github.com/withastro/starlight) · [Documentation](https://starlight.astro.build/) |
| astro | Builds websites from components and content. RidgeCast uses it for the website; for example, `src/pages/download.astro` renders the download page. | [Project](https://astro.build/) · [Documentation](https://docs.astro.build/) |
| @astrojs/check | Checks Astro files for errors. RidgeCast runs it through `npm run check` to catch problems in website components and TypeScript. | [Project](https://github.com/withastro/language-tools) · [Documentation](https://docs.astro.build/en/reference/cli-reference/#astro-check) |
| @playwright/test | Automates browser tests. RidgeCast uses it for website smoke tests; for example, `tests/site.spec.ts` exercises the built site's pages. | [Project](https://playwright.dev/) · [Documentation](https://playwright.dev/docs/intro) |
| node-html-parser | Reads HTML into a structure scripts can inspect. RidgeCast's `check-links.mjs` parses generated pages to check links. | [Project](https://github.com/taoqf/node-html-parser) · [Documentation](https://github.com/taoqf/node-html-parser#usage) |
| remark-gfm | Adds GitHub Flavored Markdown syntax, such as tables and task lists. RidgeCast enables it while preparing documentation pages in `doc-transform.mjs`. | [Project](https://github.com/remarkjs/remark-gfm) · [Documentation](https://github.com/remarkjs/remark-gfm#use) |
| remark-parse | Parses Markdown into a structure code can examine. RidgeCast uses it in `doc-transform.mjs` before transforming documentation for the website. | [Project](https://github.com/remarkjs/remark) · [Documentation](https://github.com/remarkjs/remark/tree/main/packages/remark-parse#use) |
| TypeScript | Adds type checking and compilation for JavaScript projects. The website uses it with Astro's strict configuration to check files such as `src/content.config.ts`. The online host also uses TypeScript, as described below. | [Project](https://www.typescriptlang.org/) · [Documentation](https://www.typescriptlang.org/docs/) |
| unified | Provides a pipeline for processing structured text. RidgeCast combines it with Markdown plugins in `doc-transform.mjs` to prepare documentation for the website. | [Project](https://unifiedjs.com/) · [Documentation](https://unifiedjs.com/learn/guide/introduction-to-unified/) |
| unist-util-visit | Walks through nodes in a parsed document. RidgeCast uses it in `doc-transform.mjs` to inspect and change parts of documentation pages. | [Project](https://github.com/syntax-tree/unist-util-visit) · [Documentation](https://github.com/syntax-tree/unist-util-visit#use) |

## Online host dependencies

`online-host/package.json` declares the tools used to build and test RidgeCast's online host. Its separate lockfile records resolved versions.

| Dependency | What it does and how RidgeCast uses it | Links |
| --- | --- | --- |
| Miniflare | Provides a local environment for testing Cloudflare Workers and their bindings. RidgeCast's `tests/api.test.mjs` uses it to run online-host API tests. | [Project](https://github.com/cloudflare/workers-sdk/tree/main/packages/miniflare) · [Documentation](https://developers.cloudflare.com/workers/testing/miniflare/) |
| TypeScript | Compiles and checks typed JavaScript. The online host runs `tsc` through `npm run build` before its tests. | [Project](https://www.typescriptlang.org/) · [Documentation](https://www.typescriptlang.org/docs/) |
| Wrangler | Provides the command-line tools for Cloudflare Workers. RidgeCast uses `wrangler dev` to run the host locally and its D1 command to apply local database migrations. | [Project](https://github.com/cloudflare/workers-sdk/tree/main/packages/wrangler) · [Documentation](https://developers.cloudflare.com/workers/wrangler/) |
