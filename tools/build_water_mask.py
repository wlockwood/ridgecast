"""Rebuild the bundled display-only water mask from pinned Natural Earth data."""

import gzip
import hashlib
import json
from pathlib import Path
import struct
import urllib.request

REVISION = "ca96624a56bd078437bca8184e78163e5039ad19"
BASE = f"https://raw.githubusercontent.com/nvkelso/natural-earth-vector/{REVISION}/geojson"
RESOURCES = Path(__file__).resolve().parents[1] / "resources"
OUTPUT = RESOURCES / "water"
SOURCE_MANIFEST = RESOURCES / "sources" / "water_mask_sources.json"


def main():
    polygons = []
    hashes = {}
    for name in ("ne_10m_ocean.geojson", "ne_10m_lakes.geojson"):
        with urllib.request.urlopen(f"{BASE}/{name}", timeout=45) as response:
            content = response.read(64 * 1024 * 1024 + 1)
        if len(content) > 64 * 1024 * 1024:
            raise ValueError(f"{name} exceeds the source size limit")
        hashes[name] = hashlib.sha256(content).hexdigest()
        for feature in json.loads(content)["features"]:
            geometry = feature["geometry"]
            if geometry["type"] == "Polygon":
                polygons.append(geometry["coordinates"])
            elif geometry["type"] == "MultiPolygon":
                polygons.extend(geometry["coordinates"])
            else:
                raise ValueError(f"Unexpected geometry: {geometry['type']}")
    encoded = bytearray(b"RCWATER1" + struct.pack("<I", len(polygons)))
    for rings in polygons:
        encoded.extend(struct.pack("<I", len(rings)))
        for ring in rings:
            encoded.extend(struct.pack("<I", len(ring)))
            for lon, lat in ring:
                encoded.extend(struct.pack("<ff", lon, lat))
    OUTPUT.mkdir(parents=True, exist_ok=True)
    compressed = gzip.compress(encoded, compresslevel=9, mtime=0)
    (OUTPUT / "natural-earth-water.bin.gz").write_bytes(compressed)
    SOURCE_MANIFEST.parent.mkdir(parents=True, exist_ok=True)
    SOURCE_MANIFEST.write_text(
        json.dumps({"revision": REVISION, "source_sha256": hashes,
                    "mask_sha256": hashlib.sha256(compressed).hexdigest()}, indent=2) + "\n",
        encoding="utf-8",
    )
    print(f"Wrote {len(polygons)} water polygons ({len(compressed):,} bytes)")


if __name__ == "__main__":
    main()
