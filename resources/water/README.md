# Display water mask

`natural-earth-water.bin.gz` contains Natural Earth's 1:10 million ocean and
lake polygons, including polygon holes for islands. It is used only to make
water transparent in the terrain overlay. It does not change elevation,
propagation, coverage, land-cover classes, or Site Finder scores.

Natural Earth is public domain. This cartographic dataset is generalized:
small ponds, narrow rivers, and shoreline detail may be absent. Cached NLCD
classes take precedence where available.

- [Ocean and lake data](https://www.naturalearthdata.com/downloads/10m-physical-vectors/)
- [Terms of use](https://www.naturalearthdata.com/about/terms-of-use/)
- [Pinned source repository](https://github.com/nvkelso/natural-earth-vector/tree/ca96624a56bd078437bca8184e78163e5039ad19/geojson)

Run `python tools/build_water_mask.py` from the repository root to rebuild it.
[`water_mask_sources.json`](../sources/water_mask_sources.json) records the
pinned revision and source/output SHA-256 hashes.
The script downloads its inputs only when explicitly run; the application
embeds the finished mask and uses it offline.

The gzip payload starts with `RCWATER1`, then a little-endian `u32` polygon
count. Each polygon contains a `u32` ring count; each ring has a `u32` point
count followed by longitude/latitude pairs as little-endian `f32` values.
Rings are closed and use even-odd filling to preserve islands.
