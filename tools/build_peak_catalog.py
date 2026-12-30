"""Build the bundled summit catalog from USGS GNIS and 3DEP snapshots."""

import argparse
import csv
import gzip
import io
from pathlib import Path
from tempfile import TemporaryDirectory
from zipfile import ZipFile


def records(archive):
    with ZipFile(archive) as zipped:
        member, = (name for name in zipped.namelist() if name.endswith(".txt"))
        with io.TextIOWrapper(zipped.open(member), encoding="utf-8-sig") as source:
            rows = csv.DictReader(source, delimiter="|", quoting=csv.QUOTE_NONE)
            rows.fieldnames = [field.lower() for field in rows.fieldnames]
            yield from rows


def location(row):
    return float(row["prim_lat_dec"]), float(row["prim_long_dec"])


def build(domestic, archive, all_names, samples, output):
    summits = {}
    for row in records(domestic):
        if row["feature_class"] != "Summit":
            continue
        lat, lon = location(row)
        if (lat, lon) == (0, 0) or not (-90 <= lat <= 90 and -180 <= lon <= 180):
            continue
        summits[row["feature_id"]] = row

    # GNIS feature IDs persist through edits to the name or summit coordinates.
    # These are historical estimates for the named summit.
    elevations = {}
    for row in records(archive):
        feature_id = row["feature_id"]
        if (
            feature_id in summits
            and row["feature_class"] == "Summit"
            and row["elev_in_m"]
        ):
            elevations[feature_id] = int(row["elev_in_m"])

    # 3DEP fills gaps in the archive. Reuse a sample only at its recorded
    # coordinates so a later GNIS position correction cannot inherit it.
    with samples.open(encoding="utf-8", newline="") as source:
        for sample in csv.DictReader(source):
            feature_id = sample["feature_id"]
            summit = summits.get(feature_id)
            coordinates = float(sample["latitude"]), float(sample["longitude"])
            if summit and location(summit) == coordinates:
                elevations.setdefault(feature_id, int(sample["elevation_m"]))

    variants = {}
    for row in records(all_names):
        feature_id = row["feature_id"]
        name = row["feature_name"].strip()
        if feature_id in summits and name and row["feature_name_official"] != "Official":
            variants.setdefault(feature_id, set()).add(name)

    output.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=output.parent) as directory:
        staged = Path(directory) / output.name
        with staged.open("wb") as raw, gzip.GzipFile(
            filename="", fileobj=raw, mode="wb", mtime=0
        ) as compressed, io.TextIOWrapper(compressed, encoding="utf-8", newline="") as text:
            writer = csv.writer(text, lineterminator="\n")
            writer.writerow([
                "name", "county", "state", "latitude", "longitude", "elevation_m", "aliases",
            ])
            for feature_id in sorted(summits, key=int):
                row = summits[feature_id]
                writer.writerow([
                    row["feature_name"],
                    row["county_name"],
                    row["state_name"],
                    row["prim_lat_dec"],
                    row["prim_long_dec"],
                    elevations.get(feature_id),
                    "\n".join(sorted(variants.get(feature_id, ()))),
                ])
        staged.replace(output)
    print(f"{len(summits):,} summits, {len(elevations):,} with elevations")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("domestic", type=Path, help="GNIS DomesticNames_National_Text.zip")
    parser.add_argument("archive", type=Path, help="GNIS legacy NationalFile.zip")
    parser.add_argument("all_names", type=Path, help="GNIS AllNames_National_Text.zip")
    parser.add_argument(
        "--samples", type=Path, default=Path("resources/peaks/3dep-elevation-samples.csv")
    )
    parser.add_argument(
        "output", type=Path, nargs="?", default=Path("resources/peaks/us-summits.csv.gz")
    )
    args = parser.parse_args()
    build(args.domestic, args.archive, args.all_names, args.samples, args.output)
