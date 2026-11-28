# Interactive map viewer assets

RidgeCast compiles the viewer source and the unmodified MapLibre GL JS 5.24.0
browser distribution into the desktop build. The classic JavaScript bundle
contains its worker, which starts through a blob URL on both file and hosted
origins. Export embeds that bundle with its trailing sourcemap reference
removed, the upstream CSS, and the full redistribution notice.

The source archive is the [MapLibre GL JS 5.24.0 npm tarball](https://registry.npmjs.org/maplibre-gl/-/maplibre-gl-5.24.0.tgz).
Extract from it with `tar -xf maplibre-gl-5.24.0.tgz package/dist/maplibre-gl.js package/dist/maplibre-gl.css package/dist/LICENSE.txt`.
Copy the extracted files byte-for-byte to the versioned directory. The hashes
below apply before embedding.

| Asset | SHA-256 |
| --- | --- |
| npm tarball | `5cbf83c328c9d39cb24e3f2cefc9b407d69dd104ba0b41e84c0bfbb31c44e283` |
| `maplibre-gl.js` | `45a9b07a9189ce56054c620a947ccf41e291e58c95e9b61533b740aaa65ee5cb` |
| `maplibre-gl.css` | `ab1e70d59ec40465bae7e7030da2f3ccf28133fd502e62bd598eebfadfd7a732` |
| `LICENSE.txt` | `ee5fc05a0677eaf69601d2c7db0d9ecd6cc27c3abc1d0733bc9ed34707cf8ef2` |

The default basemap makes automatic requests only to
`https://tiles.openfreemap.org`. The Positron style starts at `/styles/positron`
and can request TileJSON, vector or low-zoom raster tiles, sprite assets and
font glyphs. The viewer keeps interactive RidgeCast layers in its own 2D
canvas over the basemap. It uses the same Web Mercator camera for both layers.
The exported HTML contains no basemap tiles.

On Windows, Edge 158.0.4370.33 and Playwright Firefox 159.0 opened the bundled
probe from disk and at an intercepted HTTPS document URL. Both browsers
reported successful responses from the live service for Positron, TileJSON,
sprites, vector tiles and font glyphs. A camera move fetched new vector tiles.
The probe's embedded interactions remained available with provider requests
blocked. The production artifact's controlled browser tests run via
`node --test tools/test-web-map-export.mjs` after installing the website's
Playwright dependency and a supported browser. On Windows the test uses
installed Edge if Playwright Chromium is absent. Set `RIDGECAST_BROWSER=firefox`
to run with an installed Playwright Firefox.
