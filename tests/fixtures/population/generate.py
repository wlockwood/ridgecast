"""Regenerate city fixtures from a local WorldPop 2020 constrained USA TIFF.

Requires numpy, tifffile, and imagecodecs. Fetches public 2020 city boundaries
from Census TIGERweb only when a saved boundary file is not already present.
Usage: python tests/fixtures/population/generate.py worldpop_tiles/usa_ppp_2020_UNadj_constrained.tif
"""

import argparse
import hashlib
import json
import math
from pathlib import Path
import urllib.parse
import urllib.request

import numpy as np
import tifffile


CITY_IDS = {"boulder": "0807850", "olympia": "5351300", "burlington": "5010675"}
CENSUS_URL = (
    "https://tigerweb.geo.census.gov/arcgis/rest/services/TIGERweb/"
    "tigerWMS_Census2020/MapServer/26/query"
)


def city_boundary(output, name, geoid):
    path = output / f"{name}.boundary.json"
    if path.exists():
        return json.loads(path.read_text(encoding="utf-8"))
    query = urllib.parse.urlencode({
        "where": f"GEOID='{geoid}'",
        "outFields": "GEOID,NAME,POP100",
        "outSR": "4326",
        "returnGeometry": "true",
        "f": "json",
    })
    with urllib.request.urlopen(f"{CENSUS_URL}?{query}", timeout=30) as response:
        boundary = json.load(response)
    if "error" in boundary or len(boundary.get("features", [])) != 1:
        raise ValueError(f"Expected one Census boundary for {name}: {boundary}")
    path.write_text(json.dumps(boundary, indent=2) + "\n", encoding="utf-8")
    return boundary


def inside_rings(lons, lats, rings):
    """Even/odd containment, including holes, evaluated at pixel centers."""
    inside = np.zeros(lons.shape, dtype=bool)
    for ring in rings:
        for (x1, y1), (x2, y2) in zip(ring, ring[1:]):
            if y1 == y2:
                continue
            crossing = ((y1 > lats) != (y2 > lats)) & (
                lons < (x2 - x1) * (lats - y1) / (y2 - y1) + x1
            )
            inside ^= crossing
    return inside


def crop_pixels(tiff, page, bounds):
    row0, row1, col0, col1 = bounds
    crop = np.empty((row1 - row0, col1 - col0), dtype=np.float32)
    across = math.ceil(page.imagewidth / page.tilewidth)
    for ty in range(row0 // page.tilelength, math.ceil(row1 / page.tilelength)):
        for tx in range(col0 // page.tilewidth, math.ceil(col1 / page.tilewidth)):
            index = ty * across + tx
            tiff.filehandle.seek(page.dataoffsets[index])
            encoded = tiff.filehandle.read(page.databytecounts[index])
            decoded, _, _ = page.decode(encoded, index)
            tile = decoded[0, :, :, 0]
            top, left = ty * page.tilelength, tx * page.tilewidth
            r0, r1 = max(row0, top), min(row1, top + page.tilelength)
            c0, c1 = max(col0, left), min(col1, left + page.tilewidth)
            crop[r0 - row0:r1 - row0, c0 - col0:c1 - col0] = tile[
                r0 - top:r1 - top, c0 - left:c1 - left
            ]
    return crop


def generate(source, output):
    output.mkdir(parents=True, exist_ok=True)
    cities = []
    with tifffile.TiffFile(source) as tiff:
        page = tiff.pages[0]
        dx, dy, _ = page.tags[33550].value
        _, _, _, west, north, _ = page.tags[33922].value
        for name, geoid in CITY_IDS.items():
            feature = city_boundary(output, name, geoid)["features"][0]
            rings = feature["geometry"]["rings"]
            vertices = np.array([point for ring in rings for point in ring])
            col0 = math.floor((vertices[:, 0].min() - west) / dx)
            col1 = math.ceil((vertices[:, 0].max() - west) / dx)
            row0 = math.floor((north - vertices[:, 1].max()) / dy)
            row1 = math.ceil((north - vertices[:, 1].min()) / dy)
            crop = crop_pixels(tiff, page, (row0, row1, col0, col1))
            lons, lats = np.meshgrid(
                west + (np.arange(col0, col1) + 0.5) * dx,
                north - (np.arange(row0, row1) + 0.5) * dy,
            )
            crop[~inside_rings(lons, lats, rings)] = -99999.0
            valid = np.isfinite(crop) & (crop >= 0)
            total = float(crop[valid].sum(dtype=np.float64))
            path = output / f"{name}.tif"
            tifffile.imwrite(
                path, crop, tile=(32, 32), compression="deflate",
                photometric="minisblack", metadata=None,
                extratags=[
                    (33550, "d", 3, (dx, dy, 0.0), False),
                    (33922, "d", 6, (0.0, 0.0, 0.0, west + col0 * dx, north - row0 * dy, 0.0), False),
                    (34735, "H", 16, (1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326), False),
                    (42113, "s", 0, "-99999", False),
                ],
            )
            city = {
                "name": feature["attributes"]["NAME"],
                "fixture": path.name,
                "geoid": geoid,
                "census_population": int(feature["attributes"]["POP100"]),
                "raster_population": total,
                "valid_pixels": int(valid.sum()),
                "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
            }
            print(json.dumps(city))
            cities.append(city)
    (output / "cities.json").write_text(json.dumps(cities, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    args = parser.parse_args()
    generate(args.source, Path(__file__).resolve().parent)
