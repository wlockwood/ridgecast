"""Read-only, local constrained raster inventory. Run from a RidgeCast checkout."""
import hashlib
import json
import re
from pathlib import Path
from validate_worldpop_tiff import validate

ROOT = Path(__file__).resolve().parents[1]
CATALOG = ROOT / "crates/ridgecast-engine/src/engine/population/countries.rs"
NAME = re.compile(r"([a-z]{3})_ppp_2020_UNadj_constrained\.tif")


def inventory(folder):
    codes = set(re.findall(r'iso3: "([A-Z]{3})"', CATALOG.read_text(encoding="utf-8")))
    staged = {m[1].upper(): path for path in folder.iterdir()
              if (m := NAME.fullmatch(path.name)) and path.is_file() and not path.is_symlink()}
    rows = []
    for code in sorted(codes | staged.keys()):
        row = dict(iso3=code, catalog=code in codes, staging="absent",
                   bytes=None, sha256=None, expected_people=None,
                   distribution_permission="unverified", user_requests=None)
        rows.append(row)
        if code in staged:
            path = staged[code]
            validate(path)
            digest = hashlib.sha256()
            with path.open("rb") as stream:
                for block in iter(lambda: stream.read(1024 * 1024), b""):
                    digest.update(block)
            row.update(staging="metadata checked", bytes=path.stat().st_size,
                       sha256=digest.hexdigest())
    return dict(schema=1, product="WorldPop 2020 UN-adjusted constrained",
                scope="Local staging only. No upstream or production mirror checks.",
                expected_catalog_files=len(codes), missing_catalog_files=len(codes-staged.keys()),
                staged_files=len(staged), staged_bytes=sum(r["bytes"] or 0 for r in rows),
                expected_catalog_bytes=None, countries=rows)


if __name__ == "__main__":
    print(json.dumps(inventory(ROOT / "worldpop_tiles"), indent=2))
