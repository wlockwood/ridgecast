# LiDAR source catalog

RidgeCast's [`lidar_sources.json`](../../resources/sources/lidar_sources.json) records point-cloud,
surface and companion ground data with their coverage, access requirements,
delivery hosts and evidence. The source picker offers surface-clutter inputs:
point clouds, surface/height rasters and mixed collections that include them.
Standalone DEM/DTM products are hidden in every geographic filter. Catalog
membership does not make a source usable for radio calculations.

The configured elevation source continues to supply the propagation profile;
some sources, including Copernicus GLO-30, can include trees or buildings.
Ground records remain available as internal companion metadata where
a supplied DSM needs a matching ground reference to calculate clutter height.
That dependency does not make the LiDAR ground raster a terrain-source choice.

## Automatic source selection

Switch to **Advanced** at the right end of the menu bar to open the geodata
settings. In **Custom**, set **Top Menu Bar** to **Advanced**.

First select **ITM / Longley-Rice** in **Settings → Application Preferences**.
In **Settings → Terrain & Geodata Settings → LiDAR surface clutter**, enable
**LiDAR inside each node's land-cover blob** for the connected patch around each
node, **LiDAR along eligible node-to-node links** for screened link corridors,
or both. Both are off by default. Selecting a provider alone does not enable
measured surfaces. The controls apply to ITM; other propagation models do not
use these measured-surface scopes. See [measured-surface settings](propagation-settings.md#optional-itm-measured-surfaces)
for their limits and the role of land-cover density.

A node's blob is the connected patch of matching land cover around that node,
limited by **Blob maximum range** (1,000 m by default). It does not cover the
entire radio coverage area. Readiness probes and fallback counts do not prove
which source supplied every location.

Choose **Source selection → Automatic — regional first** in **Settings →
Terrain & Geodata Settings → LiDAR surface clutter**. Applicable regional
providers are tried before national providers. Missing coverage, unreachable
catalogs and unusable provider data can lead to another regional provider and
then a national fallback. Valid regional samples retain priority where a
fallback is needed elsewhere. Cancellation, Work Offline and resource limits
remain explicit stops rather than reasons to start another download.

Automatic mode hides the provider browser. The calculation's geography
determines which providers it queries, including both sides of a border.
For USGS and NOAA discovery, RidgeCast remembers confirmed gaps for up to seven
days to avoid repeating the same empty catalog request. An incomplete catalog
response or a failed request is eligible for another attempt. Recomputing
coverage with measured LiDAR enabled clears the saved gap records.

For a manual override, choose **Source selection → Use one source only**.
Expand the active provider's name to see its details. **Browse other sources**
starts collapsed. Expand it to see **State / province sources** and **National
sources**.
**Browse region** filters the regional list. Select a provider row to inspect
its coverage, access and ground requirements, then choose **Use only this
source** to make it active. Manual mode disables provider fallback until you
choose Automatic again. New settings use Automatic. Older saved source
choices are retained.

**Available** means RidgeCast has a reader for the provider. Live availability
and coverage depend on the provider and location. **Requires setup**
identifies routes that cannot participate as configured. Disabled catalog entries
remain visible in the manual browser and are omitted from automatic routing.

The selection is saved with the other propagation settings and applies to new
calculations. Recalculate the links or coverage you want to inspect. A running
calculation retains its captured sources rather than changing halfway through.

**Latest LiDAR activity**, below the cache figures in the same settings panel,
shows the most recent provider attempt, fallback, build or reuse event across
jobs. It is a current activity message, not a per-location provider map. The
stored surface manifest retains the actual source/survey identities and order.
To inspect a calculated link, open its Link Profile in Advanced and hover the
surface-status badge, then choose **Details** for retained sources and preparation
details. Probe counts describe sampled availability, not an exact percentage of
the route or survey quality. The profile does not retain point-by-point measured
versus estimated provenance, so it cannot identify the source at every location.
If a memory or storage limit stops preparation, reduce the requested area or
increase the corresponding cache allowance before retrying; changing providers
does not bypass these limits.

Readers use registered acquisition routes.
Readers support EPT, spatial COPC ranges, bounded LAS/LAZ files and archives,
numeric GeoTIFF/COG crops, and paired ArcGIS ImageServer exports. Discovery
includes STAC APIs and static catalogs, ArcGIS tile indexes, S3 and HTTP
inventories, and provider-specific state services. The browser explains any
source that cannot be selected, including account requirements, an unbound
delivery inventory, or a missing matching ground product.

A registered reader does not guarantee coverage at a particular location.
Unknown CRS or vertical units, changing remote objects, incomplete inventories,
unsupported raster encodings and oversized non-spatial downloads produce
explicit errors. Automatic mode reports provider attempts and fallback; a
single-source override does not substitute another dataset.

| Integration status | Meaning |
| --- | --- |
| `native` | A registered acquisition adapter can discover and process this route. Coverage, numerical metadata and access still need to be valid for the requested area. |
| `manual_import` | A local import workflow is documented. Any necessary conversion, reprojection and preparation must happen externally first. |
| `adapter_required` | Provider data is useful, but its discovery, authentication, reading or processing needs implementation. |
| `discovery_only` | A catalog, frontend or processing service is a research route rather than an automatic RF data source. |
| `excluded` | The route is intentionally outside the automatic source set, for the stated reason. |

These integration codes describe catalog-file metadata. The desktop lists use
the simpler **Available**, **Requires setup** and **Disabled in catalog** labels.
For a prepared local dataset, use **Import local surfaces…** in source details;
an unavailable remote reader does not become available by importing its files.

## Dataset sources and delivery endpoints

A provider is a dataset choice. A delivery endpoint is another location serving
the **same data**. Select a provider and open **Advanced delivery settings** only
to configure equivalent download endpoints. Endpoint labels and URL templates
are advanced transport settings, not a way to add regional or national datasets.
**Use provider delivery defaults** removes that provider's endpoint overrides
without changing source selection or clearing downloaded data.

Within each tier, enabled providers are tried by `routing_order`, with catalog
order breaking ties. All applicable regional providers precede national
providers. National feeds remain national even when their records include
state-specific research examples. Standalone ground products are internal
companions rather than clutter choices.

The supplied US inventory covers the **50 US states**, excluding Washington,
DC and US territories. It also includes automatic providers in Canada, part of Mexico, England, Wales,
the Netherlands, Hyogo and the Tokyo 23 wards, an experimental disabled source for
Nagasaki, and international research entries for Scotland, metropolitan
France and Switzerland. Disabled research
entries identify candidate data and preparation routes. Check each
dataset's survey coverage, terms and compatibility before using it. The
inventory combines statewide programs, partial county or
research footprints, and national services with state examples. A state entry
does not establish statewide coverage, two independent full-state copies, or
native RidgeCast support. Read each record's coverage and verification notes.
The USGS EPT example attached to a state is research metadata; it is not an
automatically chosen acquisition for every location in that state.

Canadian CanElevation offers classified COPC point clouds through its spatial
tile index and airborne LiDAR DSM/DTM pairs through its HRDEM project STAC.
Automatic mode can try both within their catalog envelopes; the actual surveys
cover only parts of Canada. The application groups point-cloud tiles by provider
and survey to avoid combining different acquisitions. The HRDEM ground raster
supplies the matching surface-height calculation; it does not change the selected
propagation terrain source. These sources are licensed under the Open Government
Licence - Canada and require attribution when applicable.
The Welsh Government's 2020–2023 DSM and DTM COG mosaics provide a paired
surface source in Wales. Their grids align, but the mosaic's COG
metadata does not identify the absolute vertical datum by name; source heights
are used as paired relative heights. AIST's spatial index provides Tokyo 2024
classified COPC for the 23 wards; the adapter accepts only the specified Tokyo dataset
and its CC BY 4.0 records. A separate experimental AIST route selects Open
Nagasaki records and remains disabled pending classified-ground verification.
The Hyogo provider selects original point clouds and excludes DEM-only point grids.
The Netherlands AHN4 provider pairs PDOK's DSM and DTM sheets by their map-sheet
identifier and matching grid bounds. None of these sources covers all of Europe or Japan.

For England, RidgeCast automatically requests paired one-metre surface and
ground elevation windows from the Environment Agency's WCS endpoints. For
manual tile downloads and survey selection, use the
[Defra Survey Data Download portal](https://environment.data.gov.uk/survey).
The official [surface model (DSM)](https://environment.data.gov.uk/dataset/9ba4d5ac-d596-445a-9056-dae3ddec0178)
and [ground model (DTM)](https://environment.data.gov.uk/dataset/13787b9a-26a4-4775-8523-806d13af58fc)
records describe the two datasets. The composites
contain surveys from different dates, and their geographic envelope does not
guarantee valid pixels. Attribution: © Environment Agency 2022, Open Government
Licence v3.
Other European research entries describe surface products that require a compatible
bare-ground companion. Local raster import requires externally prepared,
aligned WGS84 crops; see [local source registration](../how-to/register-local-raster-sources.md).
France's IGN point-cloud entry remains disabled because the tested official COPC
host did not provide the validator needed to safely freeze byte-range reads.
The NCALM Middle Usumacinta LiDAR survey in eastern Tabasco, Mexico, offers
paired 0.5 m highest-hit and bare-earth rasters through OpenTopography. Its
adapter retrieves bounded paired crops from the 2019 survey, which covers only
part of the region; its IGS08 heights are ellipsoidal.
Attribution: Inomata (2022), NCALM and OpenTopography, CC BY 4.0.
The remaining research entries stay disabled until their acquisition
routes and data semantics have been verified. Their envelopes are only routing
hints, not claims of complete measured coverage.

## File locations and reload

The application starts with an embedded copy of the catalog. In a background
worker it looks for an override in this order:

1. `lidar_sources.json` next to the running executable.
2. In a debug build, `resources/sources/lidar_sources.json` in the build's source checkout.
3. The embedded catalog when neither override exists.

**Source catalog settings → Reload source definitions** rereads the override. Files are limited to
**2 MiB** and must be UTF-8 JSON. An invalid or unreadable override produces a
visible warning and keeps the last valid catalog. A newer reload takes
precedence over an older worker that finishes later. Source browsing reads an
in-memory snapshot; it does not read the disk on the UI thread.

Conservative state envelopes are padded from [Natural Earth administrative
boundaries](https://github.com/nvkelso/natural-earth-vector/blob/master/geojson/ne_50m_admin_1_states_provinces.geojson),
with source details and the input digest recorded in `administrative_bounds`.
They only prune unrelated provider queries. Actual measured coverage comes
from provider inventories; unknown administrative geography remains eligible.

The catalog controls acquisition discovery endpoints and default delivery mirrors.
Saved user mirror preferences (`ItmDsmSettings.source_mirrors`) override the
catalog's endpoint order and enablement. Raw tile cache identities retain the
original canonical asset URL when a mirror serves the bytes. Editing this file
does not establish that an endpoint is fast or available. Source and companion
configuration changes receive distinct prepared-surface identities. Display
labels and mirror order do not invalidate otherwise identical measured data.
Discovery catalogs are memoized by their root URL. Custom discovery roots also
have separate persistent acquisition-selection caches, so a complete selection
from the previous root cannot bypass discovery at the new endpoint. The shipped
default roots retain their existing persistent keys for offline compatibility.
Raw point tiles and prepared surfaces retain their original cache identities;
reloading metadata does not force all measured data to refresh.

Before the first acquisition, a worker completes the initial sidecar load even
when desktop startup is still loading it asynchronously. Headless requests
use the same initial-load path. Later acquisitions reuse the loaded snapshot;
an explicit reload is required to reread an edited catalog.

## Catalog fields

The companion [`lidar_sources.schema.json`](../../resources/sources/lidar_sources.schema.json)
documents the complete version 1 structure. An editor can use the top-level
`$schema` reference for validation. The application also checks identifiers,
references, supported native bindings, URL transport and saved credentials.

| Field | Contents |
| --- | --- |
| `schema_version`, `catalog_id`, `updated_on` | File version, stable catalog identity and metadata revision date. Version 1 is currently supported. |
| `default_source_id` | A reference to a supported native source. It does not override the provider saved in an existing document. |
| `states` | Optional region records: `country` (defaults to US), subdivision `code`, readable `name`, optional conservative WGS84 `bbox`, regional `source_ids`, `national_source_ids`, and research metadata. Selectors are country-scoped (US-WA or CA-BC); legacy WA selects US-WA. References must resolve. |
| `tier`, `enabled`, `routing_order` | Explicit `regional` or `national` source tier; enablement defaults to true and order to zero. Lower order is tried first within each tier. Older catalogs infer tiers from national memberships and geographic labels. |
| `id`, `name`, `provider`, `description` | Stable source identity and readable labels. IDs use lowercase ASCII letters, digits and hyphens and must be unique. |
| `product`, `formats` | Point cloud, DSM, DTM, height above ground or mixed products, with known formats. Empty formats mean the exact format remains unverified. |
| `coverage` | Countries, regions, optional WGS84 `[west,south,east,north]` bounds and qualifications. A national label is not a completeness claim. |
| `discovery` | Interface type, canonical URL, collection IDs, asset keys and provider-specific parameters consumed by a registered adapter. Arbitrary parameters cannot register a new protocol. |
| `delivery` | Actual host group, independence classification, spatial-read evidence, mirror templates and qualifications. |
| `access` | Cost, authentication, licensing, documentation and an optional unsigned token-service endpoint. |
| `quality` | Resolution, CRS, vertical units/datum, acquisition years and surface-generation semantics. Null resolution or years mean unknown or variable values. |
| `ground` | Whether point classification, a paired DTM or an already-normalized height product is required, plus a companion source reference when known. |
| `integration` | Support level, optional registered adapter and the concrete reason for that level. Adapter identifiers are enumerated in the schema. |
| `verification`, `cautions` | Check date, evidence level, evidence URLs, limits and unresolved issues. |
| `implementation` | Optional additive metadata describing the pipeline version and reader-test scope. This does not replace endpoint verification. |

Registered adapter names group acquisition protocols rather than storage
formats. `stac`, `s3`, `inventory`, `arcgis_index`, `portal_item` and
`direct_asset` feed the numerical readers. `raster` handles ImageServer pairs;
`usgs_staged`, `noaa_mission`, `opentopography`, `neon`, `washington`, `alaska`,
`colorado`, `texas`, `minnesota`, `ohio`, `north_dakota`, `louisiana`, `montana`,
`vermont`, `wisconsin`, `indiana` and `south_dakota` bind provider-specific indexes. `usgs_ept` and
`noaa_ept` preserve the original provider settings and
cache identities. Account-based downloads and Requester Pays signing are not
implemented by declaring one of these adapters in JSON.

Discovery is bounded to 256 pages, 64 MiB of metadata, 16,384 assets and 2,048
header probes per query. Hitting a limit reports incomplete discovery or an
explicit size error. COPC uses only intersecting hierarchy nodes; large plain
LAS/LAZ and ZIP downloads can exceed the bounded whole-file reader limits.
Choose a spatial delivery route for those datasets instead of expecting an
unlimited statewide download. ArcGIS exports request numerical floating-point
pixels without a display renderer. Unverified ground epochs and visual RGB
rasters cannot be used to derive clutter.

Numerical raster extraction is limited to four million output cells per
acquisition request. For larger node areas, choose a coarser **LiDAR cell size**
or reduce node context. This output limit is separate from the source's native
resolution; finer resampling cannot create finer source detail.

Wisconsin queries the official county acquisition layer, then reads bounded
delivery tile-index shapefiles to select intersecting point files. Vermont
uses spatial tile records and pairs surface and ground products by tile ID,
year and resolution. Louisiana's original raw and edited CSV ZIP files have
separate roles: raw observations supply surface heights and edited bare-earth
observations supply ground. They do not acquire invented LAS classifications
or canopy-density measurements.

Indiana uses the official acquisition-date layer and verifies each delivery
branch's tile-grid convention against its numerical metadata before querying
nearby object prefixes. Returned geographic footprints are checked as well.
Unrecognized branches remain explicitly incomplete. South Dakota uses public
county survey archives; the ZIP reader selects LAS/LAZ member ranges and does
not download the entire county archive. ZIP metadata, member counts and
selected member sizes remain bounded, including ZIP64 packages.

## Routes that still require access or compatible data

The catalog keeps 13 clutter entries unavailable for automatic acquisition,
with a specific reason shown in the browser:

| Routes | Current requirement |
| --- | --- |
| USGS Requester Pays | AWS signing and billing credentials. The free public bucket remains separately selectable. |
| OpenTopography federal federation and Pima federation | An authenticated federal export binding; these are distinct from original-hosted bulk collections. |
| USA LiDAR frontend | An independent numerical delivery inventory rather than an application landing page. |
| Idaho project point clouds, Indiana Spatial Data Portal, North Carolina SDD | Their Globus or registered-account export workflows. Public state-hosted alternatives remain separate sources. |
| ORNL DAAC 2523 surface | Earthdata-authenticated assets and matching ground. |
| DOGAMI legacy surface and Tahoe raster collection | A verified numerical surface/ground pair; Esri GRID bundles and a point-cloud alternative do not establish that raster pair. |
| Kentucky Phase 2 and New Hampshire surfaces | Queryable, matching acquisition epochs. Advertised ground and surface mosaics cannot be assumed to match. |

Changing an integration label cannot satisfy these requirements. Ground-only
records remain hidden, including the terrain-only Earth Engine exclusion.

Unknown catalog, source and state metadata properties are accepted and retained
for forward evolution, including additive `research_handoff` information.
`discovery.parameters` and `usgs_ept_example` preserve their JSON metadata.
Unknown properties inside other typed metadata sections are currently ignored.
Required fields and known enum values remain validated. Changing a source's
`integration.status` to `native` cannot register an unsupported adapter.

Provider-specific `discovery.parameters` can override these unsigned discovery
bindings; omitted values use the reader's official endpoint. They are distinct
from equivalent-object delivery mirrors:

| Reader | Optional binding parameters |
| --- | --- |
| North Dakota | `portal_url` |
| Minnesota | `county_index_url` |
| Ohio, Vermont | `tile_index_url` |
| Montana | `project_index_url` |
| South Dakota | `county_index_url`, `archive_url` |
| Indiana | `bucket_url`, `acquisition_index_url` |

Generic S3 readers also accept `endpoint_url`/`s3_endpoint`, `bucket` and
`prefix`. These identify the same selected collection, not a substitute federal
dataset. Short-lived discovery responses are reused in bounded memory by full
URL, method and request body; pagination cursors and different search bodies
remain distinct. Reloading the catalog or changing discovery configuration
does not reuse another source's prepared products.

## Adding or updating a source

Copy a similar record and assign a new stable ID. Verify official discovery
and asset metadata; record the actual delivery host and whether the copy is
independent of existing storage. Use `adapter_required` or `discovery_only`
until the corresponding functionality exists. Record unknowns explicitly.
When a surface needs a separately listed terrain product, set
`ground.matching_source_id` to that record's ID. References must resolve; a
`paired_dtm` reference must identify a DTM or mixed-product entry.

To associate a source with a state, add its ID to that state's `source_ids`, or
to `national_source_ids` for a national feed. Set the source's `tier` explicitly
when adding a dataset, and use each ID once across the two reference lists.
New region records need a `country` and subdivision `code` unique as a pair,
a name, both reference lists and an example object
(which may be empty when no example is verified). The `states` field is
optional so older catalogs remain usable. The schema does not require exactly
50 records or claim that every listed source covers an entire state.

General delivery mirrors use `{url}` for the full canonical asset URL or
`{path}` for its full object path without a leading slash. Legacy USGS mirrors
use `{dataset}` and `{path}`. Legacy NOAA mirrors use
`{path}`, the relative object path within its bucket. Preserve these
placeholders. A mirror must serve the same format and compatible object
layout; a different provider's catalog URL is not a replacement tile URL.
Edit these overrides under the selected provider's **Advanced delivery settings**.
Independent objects share healthy equivalent backends; byte-range readers keep
their successful delivery endpoint and source validator. AWS aliases for the
same bucket share admission limits and do not add independent capacity. List
order breaks equal-load ties and orders aliases of the same backend. An empty
enabled list disables its transfers. A cached canonical object
can still be read without the mirror that originally supplied it. All delivery
URLs must use HTTPS. Explicitly documented FTP references are
allowed only as non-native catalog information, never as native mirrors.

Store canonical **unsigned** asset identities. Planetary Computer's SAS service
can issue temporary access credentials; save its service endpoint rather than
the credentials it returns. Signed Azure, AWS and Google asset URLs, access
tokens and API keys must not appear in this file. Account credentials belong
in an authentication mechanism, not in source metadata.

## Reproduce the state import

The original [`us-lidar-dsm-sources-by-state.json`](../../resources/sources/us-lidar-dsm-sources-by-state.json)
is a research input. [`tools/import-lidar-state-catalog.py`](../../tools/import-lidar-state-catalog.py)
converts it into the runtime schema and merges it with an existing catalog.
The conversion runs offline and preserves attributed research evidence in
additive metadata; it does not repeat the original HTTP checks or promote
research entries to native adapters.

From the repository root, write a reviewable merged file:

```powershell
python tools/import-lidar-state-catalog.py resources/sources/us-lidar-dsm-sources-by-state.json --output lidar_sources.review.json
```

The importer uses the bundled `resources/sources/lidar_sources.json` by default.
Use `--catalog` to select a different baseline and `--output` to choose the destination.
Use `--check` to run the conversion and verify that repeated import adds no
further records, without writing a catalog:

```powershell
python tools/import-lidar-state-catalog.py resources/sources/us-lidar-dsm-sources-by-state.json --check
```

Keep the original research input intact. Review the merged source records,
state references and evidence qualifications before adopting the output as an
override or the shipped catalog.

## Surface and evidence semantics

A DSM includes vegetation and structures; a DTM represents ground. Height
above ground and canopy-height products already describe relative clutter
height. Absolute DSMs require a verified same-survey ground companion. Readers
check acquisition identity, grid compatibility, valid cells, CRS and vertical
units before deriving `max(surface - ground, 0)`. Relative heights are placed
over the configured terrain profile. Hillshade images are visualizations and
are never accepted as numerical clutter. Supplied rasters do not receive
invented point counts, classification support or canopy-density evidence.

Acquisition plans freeze the selected point payloads or numerical raster
chunks before prefetch. The network plan unions these canonical dependencies
across links. Raw point payloads, numerical TIFF range blocks and bounded
immutable export/archive snapshots share the **Point clouds** source-data
cache cap. Numerical clutter crops and manifests use the separate **LiDAR
surfaces** cap. Valid prepared crops are reused without retrieving their
source payload again. Cached objects are checked against their persisted identity;
a changed ETag or object size cannot reuse an old hierarchy or pixel selection.

Microsoft Planetary Computer supplies both `3dep-lidar-dsm` and
`3dep-lidar-dtm`. Inspected Washington items share a survey ID and 2 m grid,
but matching coverage and valid cells must be checked per tile. Its inspected
DSM uses IDW interpolation after noise exclusion; its DTM reclassifies ground
with SMRF. These semantics differ from retaining each cell's highest return
or using the original ground classification. Collection bounds do not prove
complete national inventory. Free access and redistribution licensing are
separate questions.

NOAA's EPT catalog currently publishes some obsolete nested item links.
Research verified flat `DigitalCoast_mission_<id>.json` items and their EPT
descriptors. The static STAC reader traverses NOAA COPC child collections.
Some NOAA portal records point to USGS-hosted
EPT, so inspect asset URLs before counting another storage fallback.

S3 hostname aliases for one bucket share the same backend. A NOAA bucket and a
USGS bucket are distinct repositories but still share AWS. Azure and the
OpenTopography original collections at SDSC add different hosting domains;
OpenTopography's federated federal layers may use the same federal backend.
These distinctions do not guarantee independent operations or better uptime.

Verification levels separate actual range reads, metadata checks, official
documentation and unverified leads. Notes distinguish fresh checks from the
research handoff. A successful header read establishes a working object and
range request at that moment; it does not prove full-file validity, survey
coverage, sustained throughput or RF behavior. Preserve acquisition identity,
dates, units and datum when comparing alternate routes.
