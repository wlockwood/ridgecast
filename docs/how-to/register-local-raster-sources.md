# Register local terrain, surveys, and global land cover

Switch to **Advanced** at the right end of the menu bar. Alternatively, if you
use **Custom** mode, set **Top Menu Bar** to **Advanced** in Application Preferences.
Open **Settings → Local Terrain and Surface Sources**. Select the actual
source role before choosing a file. Import and decoding run on a cancelable
worker; the source list changes after successful validation. Imported files are
copied into a content-addressed local source directory. Keep the original survey
and its provenance separately.

RidgeCast currently accepts one-channel, north-up, geographic **EPSG:4326 WGS84**
GeoTIFFs with pixel-area registration. Rotated/sheared grids, projected CRSs and
pixel-point registration require conversion outside RidgeCast. Each raster is
limited to 128 MiB and 16 million pixels (or 64 MiB per entry if you later share the project in a portable `.rcbundle`). The decoded local source budget is
256 MiB with at most 16 decoded rasters; a large survey may need smaller crops.
Missing/NoData pixels remain missing, including inside the raster footprint.

## Bare-earth DEM

Choose **Bare-earth DEM**, declare its vertical datum, and select a GeoTIFF whose
elevation samples are in **metres**. A DEM must represent bare earth; selecting a
DSM here would declare building/canopy tops to be ground and invalidate planning.
RidgeCast does not perform vertical-datum conversion. Declare the datum accurately
and use the vertical offset when you have an independently established
alignment to the other terrain sources. Edit the offset in the selected display
units, metres or feet. Consult the provider's metadata for the datum; if it is
unknown, do not guess or assume that heights align with other sources.

Enable **Prefer local DEM before built-in terrain** to use the first valid local
sample before the usual provider cascade. **Earlier** changes the order of local
DEMs. Disable that preference to use local DEMs after built-in sources. A NoData
hole falls through to the next source. **Remove** unregisters the source and
changes RF cache identity; it retains the imported content copy. Profile summaries
name local DEM samples separately from public providers and fallback elevation.
To inspect one, choose a link crossing the raster and [open its profile](evaluate-a-radio-link.md#open-and-check-the-endpoints).
After changing sources or priority, use **Refresh profile**. In Advanced, open
**Inputs** or **Details** beside the provenance badges and look for **Local DEM**
under **Elevation sources**. NoData or a higher-priority source can cause a
different source to be used for some samples.

The source manifest lives in `terrain_config.json`. Reopening checks the copied
content and georeference at the recorded path. Keep that copy and the original
raster. If the copy is missing, corrupt or replaced, re-import the original or
the intended replacement to register it again.

## Surveyed DSM/DTM pair

Choose **Surveyed DSM/DTM pair**, declare the shared vertical datum, then select
the DSM followed by its bare-earth DTM. Both must use metres and exactly matching
WGS84 bounds, dimensions and pixel registration. Align or reproject mismatched
surveys externally before importing them.

If the files' vertical datum is not known, consult the provider's survey
metadata before declaring it; do not guess a named datum. The built-in Welsh
provider can use its matching DSM/DTM mosaics as relative heights despite its
unnamed absolute datum, but that adapter does not establish the datum of a
separately prepared local pair. The local import requires a nonempty declaration
and does not verify that the declared datum is correct.

RidgeCast derives `max(DSM − DTM, 0)` at each valid paired pixel. If either input
is NoData, the obstruction height stays unknown. The original sources and derived
height raster have separate content identities. This height enters the existing
ITM measured-surface composition when the corresponding blob/corridor treatment
is enabled under **Settings → Terrain & Geodata Settings → LiDAR surface clutter**.
Select **ITM / Longley-Rice** in **Settings → Application Preferences**, then
enable **LiDAR inside each node's land-cover blob**, **LiDAR along eligible
node-to-node links**, or both. Importing a pair alone does not enable either
scope; both default to off. Recalculate the intended link or coverage after
changing these settings. The selected DEM still supplies the terrain profile. Categorical
clutter remains the fallback for missing surveyed pixels, with the existing
water/ice treatment. The import supplies no LiDAR return-density evidence, so
categorical density remains authoritative for attenuation. See
[clutter density and measured heights](../concepts/clutter-and-lidar.md#land-cover---what-things-are-made-of)
for the assumptions and [the LiDAR catalog](../reference/lidar-source-catalog.md#automatic-source-selection)
for how to inspect link preparation and its provenance limits.

Enable or remove a pair in the source window. The default public providers and
existing propagation defaults remain available. Local surveys are recorded in
`propagation_config.json` and can be restored from their copied content offline.

## ESA WorldCover 2021 v200 categorical crops

RidgeCast can fetch WorldCover automatically for land-cover preparation. The
automatic cache samples the 10 m product at one arc-second using nearest
neighbors. Register a local crop when you need its full native resolution or
want to control the exact source file and its priority.

Choose **ESA WorldCover 2021 v200 crop** and select a geographic crop of its
categorical **Map** product. Use class-preserving cropping, without interpolation
of class codes. Full 3° product tiles exceed RidgeCast's current bounded import
size; crop the area you need externally. RGB renderings and the three-band quality
product are not categorical Map inputs.

The supported product is the 2021 v200 map. Its source schema has eleven classes,
approximately 10 m pixels at the equator, and geographic WGS84 delivery. Its
coverage excludes Antarctica and stops at 82.75° north. See the primary
[product manual, sections 3–4](https://esa-worldcover.s3.eu-central-1.amazonaws.com/v200/2021/docs/WorldCover_PUM_V2.0.pdf)
for delivery and classification limitations.

WorldCover supplements NLCD; a valid NLCD category keeps priority. Original
WorldCover values, source content identity and mapping version remain available
through the typed categorical sample API. Unknown codes and NoData map to an
unknown category, never an open-land class. RF profiles, connected footprints and
noise histograms consume the mapped categories. Both automatic and registered
WorldCover use the following defaults. The source release is `2021 v200` and
the RidgeCast mapping version is `2`.

| WorldCover class | RidgeCast settings category | Height above ground | Density factor |
| --- | --- | ---: | ---: |
| 10 Tree cover | Mixed forest | 22 m | 75% |
| 20 Shrubland | Shrub/scrub | 3 m | 20% |
| 30 Grassland | Grass/herbaceous | 0.5 m | 0% |
| 40 Cropland | Cultivated crops | 2 m | 15% |
| 50 Built-up | Developed, medium intensity | 10 m | 70% |
| 60 Bare or sparse vegetation | Barren land | 0.5 m | 0% |
| 70 Snow and ice | Persistent ice/snow | 0 m | 0% |
| 80 Permanent water | Open water | 0 m | 0% |
| 90 Herbaceous wetland | Herbaceous wetland | 1.5 m | 10% |
| 95 Mangroves | Woody wetland | 15 m | 65% |
| 100 Moss and lichen | Moss | 0.5 m | 0% |

Height and density are RidgeCast's planning assumptions. ESA labels the type of
land cover, including a single built-up category for settlements of varied
intensity. Tree cover can include sparse stands, plantations and dense forest.
The density factor weights the class's material loss rate. For example, the
default herbaceous-wetland material rate is zero, so its 10% factor adds no
material loss. In Advanced, open **Settings → Land Cover Settings → ESA
WorldCover** to see each source class beside its modeling category and current
height and density. Click a value to type a new one or drag to adjust it.
Density is read-only for categories with a zero material loss rate.
**All modeling categories** shows the full list and edits the same settings.
Class overrides apply to all sources using the category. For example, changing
**Tree cover** changes **Mixed Forest**, including NLCD mixed-forest pixels.
**Moss and lichen** uses the **Moss** settings. **Reset All Clutter Defaults**
restores heights and densities across both views. The
registered crop manifest and category settings live in `landcover_sources.json`.
Sampling registered crops offline makes no provider requests. A land-cover cap
can evict registered copies, and **Clear cache… → Land cover** or **Everything**
can remove them even when limits are disabled. Keep the original crops outside
managed cache paths so you can re-import them.

WorldCover is available under **CC BY 4.0**. When publishing maps or products,
retain the required acknowledgement and dataset citation from the official
[data access and licensing page](https://esa-worldcover.org/en/data-access).
The map attribution is: © ESA WorldCover project 2021 / Contains modified
Copernicus Sentinel data (2021) processed by ESA WorldCover consortium.

## Copernicus CLCplus Backbone crops

Choose **Copernicus CLCplus Backbone 2021 crop** or **2023 crop** for the
matching 11-class raster product. The supplied product uses a projected CRS;
first crop and reproject it externally to north-up EPSG:4326 PixelIsArea,
using nearest-neighbor resampling to preserve class codes. The same import
size and decoded-memory limits above apply. Confidence, data-score and RGB
layers are not categorical raster inputs.

NLCD remains first where it provides a valid class. For point lookups and
cached worker profiles, the **Earlier** button sets priority among registered
crops and missing or unrecognized classes fall through to the next crop.
The map overlay applies this priority at its sampled pixels. LiDAR footprint
geometry can select a whole tile, and area-weighted noise calculations select
overlapping crops at pixel centers; these paths do not guarantee per-pixel
fallback or exact overlap boundaries. RidgeCast preserves the chosen year, original code,
content identity and RF mapping version. Its initial approximation maps sealed
land to medium-intensity development, needleleaf and evergreen broadleaf to
evergreen forest, deciduous broadleaf to deciduous forest, low woody plants to
shrub, herbaceous and moss/lichen to grassland, sparsely vegetated to barren,
water to water, and ice/snow to ice/snow. The periodically herbaceous class
includes more than crops and is mapped to grassland; these categories do not
establish tree height, urban intensity, or NLCD-equivalent accuracy. Coastal
buffer, outside-area and NoData codes remain unknown.

The 2023 product includes the UK; 2021 does not. See the Copernicus product
manuals for [2021](https://eea.github.io/CLMS_documents/main/products/CLCplus_Backbone_2021_PUM_v1.html)
and [2023](https://eea.github.io/CLMS_documents/main/products/CLCplus_Backbone_2023_PUM_v1.html),
and the [data use terms](https://land.copernicus.eu/en/faq/data-use-terms-and-conditions)
for required attribution. Keep original datasets and prepared crops outside
managed caches.

## Share registered sources

[Project bundles](../reference/files-and-formats.md#portable-project-bundles)
include registered local content, derived survey heights, and explicit terrain,
clutter, propagation and Site Finder assumptions. Public download caches remain
excluded. Bundle limits are 64 MiB per entry and 256 MiB total, so use smaller
source crops when necessary. Import validates content before offering assumption
adoption; source paths are relocated to the extracted project directory.
