# City population regression fixtures

These small fixtures exercise real population data through RidgeCast's TIFF
loader and population calculations. They are test assets, not application data.
The Rust tests run offline and never use the user's cache or Python.

| City (2020 Census GEOID) | 2020 Census population | Masked WorldPop total | Difference |
| --- | ---: | ---: | ---: |
| Boulder, Colorado (`0807850`) | 108,250 | 102,677.187242046 | -5.15% |
| Olympia, Washington (`5351300`) | 55,605 | 55,124.95767376735 | -0.86% |
| Burlington, Vermont (`5010675`) | 44,743 | 43,229.6824589062 | -3.38% |

## Sources and attribution

Population pixels come from WorldPop's **2020 UN-adjusted constrained** USA
raster, `usa_ppp_2020_UNadj_constrained.tif`, distributed by WFP through
[Source Cooperative](https://source.coop/wfp/wp-pop-icunadj).
The source download is
<https://data.source.coop/wfp/wp-pop-icunadj/usa/usa_ppp_2020_UNadj_constrained.tif>.
Counts are people per pixel in EPSG:4326 at approximately three arc seconds.

WorldPop attribution: Bondarenko M., Kerr D., Sorichetta A., and Tatem A.J.
(2020). *Census/projection-disaggregated gridded population datasets for 189
countries in 2020 using Built-Settlement Growth Model (BSGM) outputs.* WorldPop,
University of Southampton, UK. <https://doi.org/10.5258/SOTON/WP00684>.
Distributed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
Modifications: cropped to each city, pixels whose centers are outside its
boundary replaced with NoData (`-99999`), and retiled/compressed. Valid pixel
values are preserved without rescaling or adjustment to match Census counts.

City boundaries and reference populations come from the U.S. Census Bureau's
[2020 TIGERweb Incorporated Places layer](https://tigerweb.geo.census.gov/arcgis/rest/services/TIGERweb/tigerWMS_Census2020/MapServer/26).
The saved `*.boundary.json` responses contain `GEOID`, `NAME`, `POP100`, and
unsimplified EPSG:4326 boundary rings, including holes. The boundary vintage is
January 1, 2020; `POP100` is the 2020 Census count. Retrieved October 1, 2026.

## Independent expectations and tolerances

`generate.py` reads only the source TIFF tiles intersecting each city and masks
the crop using an even/odd point-in-polygon test at raster pixel centers.
`cities.json` records a direct NumPy float64 sum of finite, nonnegative pixels,
their count, and SHA-256 hashes of the resulting fixtures. These expectations
are generated independently of RidgeCast's Rust population code.

The nine Rust tests check:

- Every raster pixel sampled once, including NoData, reproduces the independent
  total to relative tolerance `1e-9`.
- Area-weighted sampling and subdivision into four quarter-area samples
  preserve that total to relative tolerance `1e-9`.
- The actual global map lattice reproduces the total at 25, 50, and 100 m
  resolutions within 2%, 3%, and 8%, respectively. Coarser sampling can miss
  small concentrations of population. These tolerances are fixed across cities.
- The default 50 m population query agrees with the explicit 50 m query.
- A circle enclosing the crop divides population by valid pixel area, excluding
  NoData beyond city boundaries, to relative tolerance `1e-9`.
- Both raw raster and hex estimates are within 10% of the independent Census
  count. This wider bound allows model, national UN adjustment, and boundary
  rasterization differences; it is separate from the calculation checks.

The global lattice uses a longitude scale fixed at 45 degrees. Ground cell area
must change with latitude. The city tests catch using the nominal area instead:
before correction, Boulder was 7.47% low and Olympia 3.92% high at 25 m.

## Regeneration and execution

Install `numpy`, `tifffile`, and `imagecodecs` in your Python environment, obtain
the country raster separately, then run from the repository root:

```powershell
python tests/fixtures/population/generate.py worldpop_tiles/usa_ppp_2020_UNadj_constrained.tif
cargo test --lib engine::population::city_tests
```

Regeneration reuses the saved Census responses and works offline. Delete a
specific boundary response only when intentionally refreshing it from the
fixed 2020 service. Review changes to expected totals and fixture hashes.
