# Compact COPC fixture

`autzen.copc.laz` is copied unchanged from `las` 0.9.11,
`tests/data/autzen.copc.laz`, in the published crates.io package for
[las-rs](https://github.com/gadomski/las-rs). It contains 107 points and is
4,368 bytes. SHA-256:
`b68932a811e1df9b508d92f72ddf8a72a812acf5d0a5cbe13c720c1f0eada599`.

Its WKT declares horizontal EPSG:2992 (NAD83 / Oregon GIC Lambert,
international feet) and NAVD88 elevations in US survey feet. Tests use those
physical metadata declarations and compare streamed COPC point/surface results
against the ordinary LAS reader. This is a codec/selection fixture, not evidence
of live provider coverage or survey suitability.

Upstream is distributed under the MIT license, reproduced in `LICENSE.txt`.
