# Third-party notices

Exact Rust dependency versions are recorded in `Cargo.lock`. The documentation
website has its own dependency lockfile, `website/package-lock.json`.
Dependencies retain the license terms in their source distributions.

## Unicode grapheme-break test data

`tests/fixtures/shortname/GraphemeBreakTest-17.0.0.txt` (SHA-256 `e2d134d2c52919bace503ebb6a551c1855fe1a1faec18478c78fff254a1793ec`) and `GraphemeBreakTest-18.0.0.txt` (SHA-256 `b0cf047ee94485bbdc846de2b902f5f8a815f6b674f9d04223cddadd91c9df31`) are unmodified Unicode Character Database files, retrieved on 2026-10-04. They are used only by the test suite and are not compiled into the application. They are © Unicode, Inc. and distributed under the [Unicode License v3](https://www.unicode.org/license.txt); see also the [Unicode terms of use](https://www.unicode.org/terms_of_use.html).

## USPS abbreviation conventions

The shortname dictionaries in `src/shortname/dictionaries/` restate factual word-to-abbreviation pairs from [USPS Publication 28](https://pe.usps.com/text/pub28/), Appendix B (state, possession and directional codes) and Appendix C1 (street suffixes), in label capitalization. No USPS text or table layout is reproduced. The selection and its review status are recorded in `resources/sources/shortname_sources.json`.

## Regional OpenStreetMap water tiles

RidgeCast downloads regional water polygons served by
[OpenFreeMap](https://openfreemap.org/) using the
[OpenMapTiles](https://openmaptiles.org/) schema. The served map data is derived
from OpenStreetMap and is available under the Open Database License (ODbL),
with credit to OpenStreetMap and its contributors. OpenFreeMap's software
license does not relicense the served data.

Attribution: [OpenFreeMap](https://openfreemap.org/),
[© OpenMapTiles](https://openmaptiles.org/),
[data © OpenStreetMap contributors — ODbL](https://www.openstreetmap.org/copyright).
See [OpenStreetMap copyright and licensing](https://www.openstreetmap.org/copyright)
and [water sources and provenance](docs/reference/water-mask-provenance.md).
Cached tiles are downloaded data, distinct from the bundled public-domain
Natural Earth fallback below.

## Interactive map export

RidgeCast embeds [MapLibre GL JS 5.24.0](https://github.com/maplibre/maplibre-gl-js/releases/tag/v5.24.0)
in each exported HTML map. Its BSD-3-Clause license and bundled dependency
notices are preserved in `src/app/web_map_export/viewer/vendor/maplibre-5.24.0/LICENSE.txt`
and embedded in the exported file. The build uses the pinned upstream npm
distribution and requires no npm install. The asset provenance and browser
checks are recorded in `src/app/web_map_export/viewer/README.md`.

The optional basemap streams [OpenFreeMap](https://openfreemap.org/) Positron
style resources and credits OpenFreeMap, OpenMapTiles and OpenStreetMap
contributors on the map. See the [service terms](https://openfreemap.org/tos/)
and [OpenStreetMap data license](https://www.openstreetmap.org/copyright).

The optional Google Maps preview loads an image from Google's Maps Static API
when the reader opens the preview. The HTML contains a signed URL and preserves
the attribution on the image. See the [Maps Static API documentation](https://developers.google.com/maps/documentation/maps-static/quick-reference)
and [interactive map guide](docs/how-to/share-an-interactive-map.md).

## Natural Earth water polygons

`resources/water/natural-earth-water.bin.gz` is derived from Natural Earth's
1:10 million ocean and lake polygons. The data is public domain and can be
modified and redistributed. RidgeCast converts the polygon coordinates into
a compressed binary mask source for terrain display. The pinned source
revision, hashes, format, and rebuild instructions are recorded in
[Water sources and mask provenance](docs/reference/water-mask-provenance.md).

- [Natural Earth physical vectors](https://www.naturalearthdata.com/downloads/10m-physical-vectors/)
- [Natural Earth terms of use](https://www.naturalearthdata.com/about/terms-of-use/)

## Irregular Terrain Model

`cpp/ntia_itm.cpp` is derived from the U.S. National Telecommunications and Information Administration (NTIA), Institute for Telecommunication Sciences, `ITMDLL.cpp` release dated June 26, 2007. That code is a C++ translation of the Longley–Rice Irregular Terrain Model.

The original work was developed by U.S. Government employees and released as public-domain software in the United States. NTIA grants worldwide permission for the rights it may hold outside the United States and asks that derivative works acknowledge NTIA and describe their changes. The NTIA software is provided without warranty.

RidgeCast integrates the model through a Rust/C++ bridge. Changes documented
on July 28, 2026 include portable calling conventions, non-Windows builds, and
automatic cleanup of temporary allocations. On October 3, 2026, RidgeCast
added bounded reuse of per-thread profile scratch storage. The
[propagation model reference](docs/concepts/propagation-models.md) describes
the settings and behavior exposed by RidgeCast.

Authoritative project and terms:

- [NTIA ITS Irregular Terrain Model](https://github.com/NTIA/itm)
- [NTIA ITM software disclaimer and release terms](https://github.com/NTIA/itm/blob/master/LICENSE.md)

## CRC Canada complete outdoor P.1812

`cpp/third_party/crc_p1812` is from [crc-covlib revision 62e7b871e28db6aaa93ab2e3864d9f89dd147a68](https://github.com/ic-crc/crc-covlib/tree/62e7b871e28db6aaa93ab2e3864d9f89dd147a68). RidgeCast uses the outdoor P.1812-7 procedures with the ITU-advised P.1812-6 troposcatter correction. Changes on 2026-10-02 add a Rust/C++ bridge and two portability fixes (a string header and explicit constexpr lambda captures); equations remain unchanged. Source hashes and independent validation lineage are documented in [scientific model provenance](docs/reference/scientific-models.md).

MIT License

Copyright (c) 2025 His Majesty the King in Right of Canada, as represented by the Minister of Industry through the Communications Research Centre Canada.

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the “Software”), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED “AS IS”, WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

## ITU atmospheric radio-noise coefficients

The atmospheric-only embedded coefficient pack and Rust port derive from [ITU-R-HF revision 82017594a1c6cacfaa7e86954c4ae7b3a5825a3d](https://github.com/ITU-R-Study-Group-3/ITU-R-HF/tree/82017594a1c6cacfaa7e86954c4ae7b3a5825a3d), P372 software 14.3, developed collaboratively by ITU-R Study Group 3 participants. Its source notice permits implementing and revising the Recommendations free from copyright assertions and provides the software without warranties. RidgeCast acknowledges these contributors. Only atmospheric coefficient arrays are embedded; ionospheric data and the unrelated common header are not redistributed. The extracted pack, source hashes and implementation scope are recorded in [scientific model provenance](docs/reference/scientific-models.md).

## WorldPop population data and Census fixtures

RidgeCast downloads full WorldPop 2020 UN-adjusted constrained country rasters
as needed. The source checkout includes small test crops of the U.S. raster
for Boulder, Burlington, and Olympia. The crops mask pixels outside each city
and preserve values inside it. Credit M. Bondarenko, D. Kerr, A. Sorichetta,
and A. J. Tatem (2020), WorldPop, University of Southampton.
[WorldPop dataset and citation](https://hub.worldpop.org/doi/10.5258/SOTON/WP00684) · [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/)

The fixture boundaries and reference counts come from the U.S. Census
Bureau's 2020 TIGERweb Incorporated Places layer.
`tests/fixtures/population/README.md` records the exact inputs and crop method.
[TIGERweb layer](https://tigerweb.geo.census.gov/arcgis/rest/services/TIGERweb/tigerWMS_Census2020/MapServer/26)

## ESA WorldCover

RidgeCast supports user-registered ESA WorldCover 2021 v200 crops. WorldCover
is distributed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
The provider lists the citation and attribution for published maps.
[WorldCover terms and attribution](https://esa-worldcover.org/en/data-access) · [Register local raster sources](docs/how-to/register-local-raster-sources.md)

## LiDAR and P.1812 test fixtures

- The compact `tests/fixtures/lidar/autzen.copc.laz` fixture is copied unchanged
  from the published `las` 0.9.11 package. The MIT notice and file hash are kept
  alongside it. [las-rs](https://github.com/gadomski/las-rs)
- The 19 P.1812 reference profiles and results in
  `tests/fixtures/p1812_complete/` come from the ITU Working Party 3K MATLAB/Octave
  reference at revision `6e2f00b662544a4320e6ba7c93e4f8b09c7a4c62`. The original
  notice and file hashes are retained there. The separate comparison driver
  comes from CRC Canada's MIT-licensed implementation.
  [Validation provenance](docs/reference/scientific-models.md)
