# Regional land-cover sources

Land-cover maps classify what is on the ground, such as forest, crops, water,
or built-up land. RidgeCast uses these categories to estimate clutter; they do
not measure the height or density of an individual tree or building. Different
datasets have different class definitions, dates, resolutions, and gaps.

## Sources currently usable in RidgeCast

- **United States:** NLCD is the preferred land-cover source wherever a valid
  NLCD category is available: the existing 2021 product for the contiguous
  states, 2016 for Alaska, and 2001 for Hawaii. The Alaska and Hawaii
  classifications are older legacy products and use different methods from
  the contiguous US data. NLCD class 32 (unconsolidated shore) uses barren-land
  clutter assumptions, while the original code remains available in provenance.
  See [MRLC's data services](https://www.mrlc.gov/data-services-page)
  and [data sources and caches](data-sources-and-caches.md).
- **Beyond NLCD:** [ESA WorldCover 2021 v200](https://esa-worldcover.org/en/data-access)
  provides approximately 10 m categorical land cover under CC BY 4.0, with
  attribution. It covers land outside Antarctica to 82.75° north. RidgeCast
  downloads one-degree crops as needed, sampling the approximately 10 m source
  at one arc-second (about 30 m at the equator) using nearest-neighbor class
  selection. It can also use higher-resolution prepared local crops; see
  [registration instructions](../how-to/register-local-raster-sources.md#esa-worldcover-2021-v200-categorical-crops)
  for input limits, the class mapping, and default heights and density factors.
  WorldCover is a 2021 classification,
  and its categories are not equivalent to NLCD's.
- **Canadian high Arctic:** [Natural Resources Canada's 2020 land-cover map](https://open.canada.ca/data/en/dataset/ee1580ab-a23d-4f86-a09b-79763677eb47)
  is downloaded where available beyond WorldCover's northern limit. Its 30 m
  classes are mapped approximately to RidgeCast categories. A northern Canadian
  site can have usable terrain heights and still lack a land-cover category.
  In that case RidgeCast has no category there to estimate signal loss through
  clutter, even when a modeled height is available.
- **Northern Greenland:** Where the above sources lack data, RidgeCast can use
  the [2021 MODIS MCD12Q1 v061 Type 1 mosaic](https://zenodo.org/records/8338928)
  by Rolf Simoes / OpenGeoHub, derived from MODIS data. Its roughly 500 m source
  pixels are far coarser than the one-arc-second crops RidgeCast produces and
  may misclassify local terrain. The first use downloads the entire 132.5 MB
  (about 126 MiB) mosaic; RidgeCast reuses the verified cached file for later
  crops while it remains in the land-cover cache. Prepare the needed crops
  online before working offline. The mosaic is [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/):
  provide attribution and a license link, indicate changes, and follow the
  share-alike terms when sharing adapted data.
- **Europe and UK:** prepared local [Copernicus CLCplus Backbone](https://land.copernicus.eu/en/products/clc-backbone)
  2021 and 2023 categorical crops can be registered after external reprojection.
  See [registration instructions](../how-to/register-local-raster-sources.md#copernicus-clcplus-backbone-crops).

RidgeCast checks these sources in order at each point:

1. Valid US NLCD.
2. The first registered crop with a valid category, in registration order.
3. Automatic data where available, starting with WorldCover, then Canadian
   high-Arctic data, then northern Greenland MODIS.

RidgeCast briefly retries temporary NLCD download failures before fetching a
fallback. A complete NLCD tile needs no WorldCover download.

If all sources have gaps at the point, the category stays unknown. Map colors
follow the same priority. Some LiDAR and noise calculations work with whole
crops or sample pixel centers, so their handling of boundaries can differ.
RidgeCast maps source classes to its own assumed clutter heights and densities;
see [how land cover affects signal loss](../concepts/clutter-and-lidar.md#land-cover---what-things-are-made-of).
To fetch missing land cover for an area or an upcoming calculation, use
[offline preparation](../how-to/work-offline-and-manage-caches.md).
Automatically cached WorldCover and Canadian crops now include an integrity
check. Older cached crops without that check must be downloaded again before
they can be used, including for offline work; prepare the area while online.

## Other sources to investigate

These are research candidates, not a promise of automatic downloads or support
for importing their native class codes. Before integrating a source, check its
current license, attribution, coverage, version, download method, class mapping,
and NoData behavior. A map-image service alone does not supply the original
categorical values needed for calculations.

| Region | Candidate | Practical considerations |
| --- | --- | --- |
| Canada outside the high Arctic | [Land Cover of Canada 2020](https://open.canada.ca/data/en/dataset/ee1580ab-a23d-4f86-a09b-79763677eb47) | The national classification extends beyond the high-Arctic portion RidgeCast currently downloads. |
| Canada, US, Mexico | [North American Land Change Monitoring System](https://www.cec.org/north-american-land-change-monitoring-system/) | Harmonized 30 m land cover for the three countries. The 2020 continental product combines different national mapping years and methods. Check current download and reuse terms for the chosen delivery, and retain NLCD priority in the US. |
| UK | [UKCEH Land Cover Maps](https://www.ceh.ac.uk/data/ukceh-land-cover-maps) | Detailed UK-specific habitat classifications. Licensing and redistribution terms depend on use and product; verify them before incorporating a distribution route. |
| Japan | [JAXA high-resolution land-use and land-cover maps](https://www.eorc.jaxa.jp/ALOS/en/dataset/lulc_e.htm) | Recent Japan products provide 10 m maps with 15 categories. [Registration is required](https://eolp.jaxa.jp/research/HRLULC.html) for downloads; verify terms and access before automation. |

These sources would need their own explicit classification crosswalks and
source identity. Reprojecting categorical rasters must preserve class codes;
interpolating them creates invalid categories. Account for different observation
dates and incomplete data where sources meet or overlap.

For measured surface sources, see the [LiDAR source catalog](lidar-source-catalog.md).
