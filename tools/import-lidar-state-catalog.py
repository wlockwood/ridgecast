#!/usr/bin/env python3
"""Merge the supplied state research handoff into RidgeCast's v1 source catalog.

This is an offline metadata conversion. It does not verify endpoints or implement
adapters. Original research records and their verification claims are retained and
attributed to the handoff. Existing source behavior is never changed.

Example:
  python tools/import-lidar-state-catalog.py resources/sources/us-lidar-dsm-sources-by-state.json \
      --output .superpowers/merged-lidar-sources.json
  python tools/import-lidar-state-catalog.py resources/sources/us-lidar-dsm-sources-by-state.json --check
"""

from __future__ import annotations

import argparse
import copy
import hashlib
import json
import re
from collections import Counter
from pathlib import Path
from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit


PRODUCTS = {"point_cloud", "dsm", "dtm", "height_above_ground", "mixed"}
VERIFICATIONS = {
    "file_range_read": "range_read",
    "catalog_or_listing_retrieved": "metadata",
    "official_documentation": "documentation",
    "search_only": "unverified",
}
SHARED_IDS = {
    "usgs-public-ept": ["usgs-3dep-ept"],
    "microsoft-planetary-computer-3dep": [
        "microsoft-3dep-copc", "microsoft-3dep-dsm", "microsoft-3dep-dtm"
    ],
    "noaa-digital-coast": ["noaa-coastal-ept", "noaa-coastal-copc"],
    "usgs-staged-lpc": ["usgs-3dep-staged-laz"],
    "opentopography-original-hosted": ["opentopography-original-hosted"],
}
PRODUCT_LABELS = {
    "point_cloud": "point clouds", "dsm": "DSM", "dtm": "ground / DTM",
    "height_above_ground": "height above ground", "mixed": "mixed products",
}


def read_json(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8-sig"))


def unique(values: list) -> list:
    result = []
    for value in values:
        if value not in result:
            result.append(value)
    return result


def endpoint_key(url: str) -> str:
    """Normalize transport spelling only; retain survey/collection parameters."""
    parts = urlsplit(url)
    query = urlencode(sorted(parse_qsl(parts.query, keep_blank_values=True)))
    return urlunsplit((parts.scheme.lower(), parts.netloc.lower(),
                       parts.path.rstrip("/"), query, parts.fragment))


def safe_id(value: str) -> str:
    result = re.sub(r"[^a-z0-9]+", "-", value.lower()).strip("-")
    if not result:
        result = "research-source"
    if len(result) > 128:
        result = result[:110].rstrip("-") + "-" + hashlib.sha256(
            value.encode("utf-8")).hexdigest()[:12]
    return result


def new_id(proposed: str, code: str, ids: set[str]) -> str:
    candidate = safe_id(proposed)
    if candidate not in ids:
        return candidate
    base = safe_id(code.lower() + "-research-" + proposed)
    candidate = base
    suffix = 2
    while candidate in ids:
        candidate = safe_id(base[:115] + "-" + str(suffix))
        suffix += 1
    return candidate


def usable_url(url: object) -> bool:
    return isinstance(url, str) and url.startswith(("https://", "ftp://"))


def product_url(url: str, product: str) -> bool:
    """Avoid assigning a known DSM service or sample LAS to ground products."""
    lower = url.lower()
    if "imageserver" in lower:
        if product == "point_cloud":
            return False
        if product == "dtm" and ("dsm" in lower or "digitalsurface" in lower):
            return False
        if product == "dsm" and re.search(r"(?:dtm|dem|bareearth)", lower):
            return False
    if product != "point_cloud" and lower.endswith((".las", ".laz", ".zlas", "ept.json")):
        return False
    if product in {"dsm", "dtm"} and re.search(r"(?:-|_)las\d*\.zip$", lower):
        return False
    if product == "dtm" and re.search(r"(?:_|/)dsm[^/]*\.tif", lower):
        return False
    return True


def select_endpoint(record: dict, product: str) -> tuple[str, str, bool]:
    access = record.get("access", {})
    api = access.get("api_url")
    # NEON's handoff explicitly documents the separate raster product code.
    if isinstance(api, str) and "neonscience.org/api/v0/products/DP1.30003.001" in api:
        if product in {"dsm", "dtm"}:
            api = api.replace("DP1.30003.001", "DP3.30024.001")
    candidates = [("api_url", api), ("download_url", access.get("download_url")),
                  ("catalog_url", access.get("catalog_url")),
                  ("landing_page", access.get("landing_page"))]
    candidates = [(role, url) for role, url in candidates
                  if usable_url(url) and product_url(url, product)]
    # Prefer a documented HTTPS route without silently rewriting FTP URLs.
    candidates.sort(key=lambda pair: pair[1].startswith("ftp://"))
    for role, url in candidates:
        lower = url.lower()
        protocols = " ".join(access.get("protocols", [])).lower()
        if lower.startswith("ftp://"):
            return url, "ftp_directory", False
        if "imageserver" in lower:
            return url, "arcgis_image_server", True
        if "mapserver" in lower or "featureserver" in lower:
            return url, "arcgis_map_server", True
        if "/sharing/rest/" in lower:
            return url, "custom_json", True
        if lower.endswith((".tif", ".tiff")):
            return url, "direct_raster", True
        if lower.endswith("ept.json"):
            return url, "custom_json", True
        if ("stac" in protocols and role == "api_url") or "/api/stac/" in lower:
            return url, "stac_api", True
        if lower.endswith(("collection.json", "catalog.json")) and "stac" in lower:
            return url, "stac_catalog", True
        if "list-type=" in lower or ("prefix=" in lower and ".s3." in lower):
            return url, "s3_compatible" if "sdsc.edu" in lower else "s3_prefix", True
        if role == "api_url" and ("/api/" in lower or "execute-api." in lower):
            return url, "rest_api", True
        if lower.endswith((".json", ".geojson")) or lower.endswith("/project"):
            return url, "custom_json", True
        if lower.endswith((".las", ".laz", ".zlas", ".zip")):
            return url, "web_catalog", True
        if ("s3.amazonaws.com/" in lower or "s3.us-" in lower
                or "/pub/data/" in lower or "/archive/" in lower):
            return url, "http_directory", True
        # Prefer a subsequent catalog over a bare download job endpoint.
        if role == "download_url" and lower.rstrip("/").endswith("/download"):
            continue
        if role in {"catalog_url", "landing_page"}:
            return url, "portal", False
    raise ValueError(f"No supported discovery URL on {record.get('id')}")


def attach_record(source: dict, record: dict, code: str | None) -> None:
    extension = source.setdefault("research_handoff", {})
    records = extension.setdefault("records", [])
    item = {"state_code": code, "record": copy.deepcopy(record)}
    if item not in records:
        records.append(item)
    if code:
        region = "US-" + code
        regions = source["coverage"]["regions"]
        if region not in regions:
            regions.append(region)


def convert(record: dict, code: str, product: str, date: str) -> dict:
    url, dtype, machine = select_endpoint(record, product)
    access = record.get("access", {})
    verification = record.get("verification", {})
    relationship = record.get("hosting", {}).get("relationship_to_usgs", "unknown")
    backend = record.get("hosting", {}).get("backend_hosts", [])
    protocols = " ".join(access.get("protocols", []))
    formats = list(record.get("formats", []))
    if product in {"dsm", "dtm", "height_above_ground"}:
        formats = [f for f in formats if not re.search(r"\b(?:LAS|LAZ|COPC|EPT|zLAS)\b", f, re.I)]
    spatial = "service_crop" if dtype == "arcgis_image_server" else "unknown"
    if any("COG" in f.upper() or "COPC" in f.upper() or f.upper() == "EPT" for f in formats):
        spatial = "format_capable"
    # Report bytes as observed by the handoff, not as a new importer check.
    if verification.get("level") == "file_range_read" and len(record.get("products", [])) == 1:
        spatial = "range_verified"
    auth = access.get("authentication", "unknown")
    if auth == "api_token":
        auth = "anonymous_sas" if "planetarycomputer" in url else "api_key"
    technical = record.get("technical_access", {})
    cautions = [
        "Imported research metadata; verification claims belong to the supplied handoff and were not rechecked by this importer.",
        "State association and program scope do not establish complete state coverage, matching surveys or native RF support.",
    ]
    if not formats:
        cautions.append("The handoff did not establish a separate raster encoding for this product; inspect provider metadata.")
    if "ftp" in json.dumps(access).lower():
        cautions.append("Documented FTP references are catalog-only; use the recorded HTTPS route when available.")
    if product in {"dsm", "dtm", "height_above_ground"}:
        cautions.append("External reprojection, grid alignment and vertical-unit conversion may be needed before manual raster import.")
    params = {"handoff_endpoint_role": "provider research endpoint"}
    # Keep free-form instructions outside discovery.parameters: that field's
    # runtime validator intentionally accepts URL strings rather than URL prose.
    for key in ("stac_collection_id", "bucket", "aws_region"):
        if key in technical:
            params[key] = copy.deepcopy(technical[key])
    if "neonscience.org/api/v0/products/" in url and code:
        params["research_scope_id"] = record["id"]
    return {
        "id": safe_id(record["id"]), "name": record["name"],
        "provider": record["provider"], "product": product,
        "description": record.get("description", ""), "formats": formats,
        "coverage": {"countries": ["US"], "regions": ["US-" + code] if code else [],
                     "bbox": None, "notes": record.get("coverage_notes", "Coverage requires inspection.")},
        "discovery": {"type": dtype, "url": url, "collections": [],
                      "asset_keys": [], "parameters": params},
        "delivery": {
            "host_group": safe_id(backend[0] if backend else urlsplit(url).netloc),
            "independence": {"independent_host": "independent_host", "usgs_hosted": "same_backend"}.get(relationship, "unknown"),
            "spatial_reads": spatial,
            "mirrors": [{"id": "primary", "label": "Research access route",
                         "url_template": url, "enabled": True}] if url.startswith("https://") else [],
            "notes": record.get("hosting", {}).get("evidence", "Backend not established.")},
        "access": {"cost": access.get("cost", "free"), "authentication": auth,
                   "licensing": "Free access reported by the handoff; inspect collection terms before reuse or redistribution.",
                   "documentation_url": access.get("landing_page") or url, "token_url": technical.get("token_endpoint")},
        "quality": {"resolution_m": None, "horizontal_crs": "Inspect survey metadata; not inferred from state or service scope.",
                    "vertical_units": "Unknown; inspect and convert per survey.",
                    "vertical_datum": "Unknown; inspect survey metadata.", "acquisition_years": None,
                    "surface_semantics": record.get("description", "Inspect provider product metadata.")},
        "ground": {"requirement": "point_classification" if product == "point_cloud" else "paired_dtm" if product == "dsm" else "already_normalized" if product == "height_above_ground" else "not_applicable",
                   "matching_source_id": None, "notes": "No ground companion is inferred solely from shared provider or state; confirm survey, grid, units and vertical datum."},
        "integration": {"status": "adapter_required" if machine else "discovery_only", "adapter": None,
                        "reason": "A provider discovery/download adapter is required; this importer adds metadata only." if machine else "Portal, account workflow or unresolved file delivery; no supported machine adapter established."},
        "verification": {"checked_on": verification.get("checked_date", date),
                         "level": VERIFICATIONS.get(verification.get("level"), "unverified"),
                         "notes": "Attributed to supplied research handoff; not independently reverified during import. " + verification.get("notes", ""),
                         "evidence_urls": unique([u for u in verification.get("evidence_urls", []) if usable_url(u)])},
        "cautions": cautions,
    }


def identities(source: dict) -> set[tuple]:
    scope = source["discovery"].get("parameters", {}).get("research_scope_id")
    urls = [source["discovery"]["url"]]
    # Exact documented aliases can establish identity even when disabled due to
    # transient transport problems; never equate independent hosts by hostname.
    urls += [m["url_template"] for m in source.get("delivery", {}).get("mirrors", [])]
    return {(source["product"], endpoint_key(url), scope) for url in urls}


def candidate_keys(record: dict, converted: dict) -> set[tuple]:
    result = identities(converted)
    # Single-product catalog/landing routes can match an existing detailed entry.
    # Do not use NOAA's global index to collapse unrelated regional surveys.
    if len(record.get("products", [])) == 1:
        for role in ("catalog_url", "download_url"):
            url = record.get("access", {}).get(role)
            if usable_url(url) and "noaa-nos-coastal-lidar-pds" not in url:
                if endpoint_key(url) not in {
                    endpoint_key("https://portal.opentopography.org/datasets"),
                    endpoint_key("https://data.neonscience.org/data-products/DP1.30003.001"),
                }:
                    result.add((converted["product"], endpoint_key(url),
                                converted["discovery"]["parameters"].get("research_scope_id")))
    return result


def merge(handoff: dict, original: dict, input_name: str) -> tuple[dict, dict]:
    if original.get("schema_version") != 1 or not isinstance(handoff.get("states"), list):
        raise ValueError("Expected a RidgeCast v1 catalog and a state research handoff")
    catalog = copy.deepcopy(original)
    existing_count = len(catalog["sources"])
    by_id = {source["id"]: source for source in catalog["sources"]}
    if len(by_id) != existing_count:
        raise ValueError("Input catalog contains duplicate source IDs")
    report = {"input_state_count": len(handoff["states"]), "input_entries": 0,
              "regional_entries": 0, "national_supplements": 0,
              "existing_source_count": existing_count, "added_sources": [],
              "deduplicated_products": [], "shared_mappings": {}, "ambiguities": []}
    date = handoff.get("research_date", catalog["updated_on"])
    shared_map = {}
    for record in handoff.get("shared_national_sources", []):
        mapped = [id for id in SHARED_IDS.get(record["id"], []) if id in by_id]
        if not mapped and record["id"] == "opentopography-original-hosted":
            source = convert(record, "", "point_cloud", date)
            source["id"] = new_id(record["id"], "us", set(by_id))
            catalog["sources"].append(source)
            by_id[source["id"]] = source
            mapped = [source["id"]]
            report["added_sources"].append(source["id"])
        if not mapped:
            report["ambiguities"].append({"shared_id": record["id"], "reason": "No corresponding existing shared source; no native adapter invented."})
        for id in mapped:
            attach_record(by_id[id], record, None)
        shared_map[record["id"]] = mapped
    report["shared_mappings"] = shared_map
    index = {}
    for source in catalog["sources"]:
        for key in identities(source):
            index.setdefault(key, []).append(source["id"])
    old_states = {state["code"]: state for state in catalog.get("states", [])}
    states = []
    seen_codes = set()
    for state in handoff["states"]:
        code = state["state_code"]
        if not re.fullmatch(r"[A-Z]{2}", code) or code in seen_codes:
            raise ValueError(f"Invalid or duplicate state code {code!r}")
        seen_codes.add(code)
        entry = copy.deepcopy(old_states.get(code, {"code": code, "name": state["state_name"], "source_ids": [], "national_source_ids": []}))
        entry["name"] = state["state_name"]
        entry.setdefault("source_ids", [])
        # National availability is explicitly a discovery option, not coverage.
        national = unique([id for ids in shared_map.values() for id in ids])
        entry["national_source_ids"] = unique(entry.get("national_source_ids", []) + national)
        entry["coverage_notes"] = "National choices are candidate feeds with incomplete/project-specific coverage; inspect footprints and acquisition dates for the target area."
        entry["usgs_ept_example"] = copy.deepcopy(state.get("verified_usgs_ept_fallback"))
        entry["research_handoff"] = {k: copy.deepcopy(v) for k, v in state.items() if k not in {"sources", "verified_usgs_ept_fallback"}}
        for record in state.get("sources", []):
            report["input_entries"] += 1
            if record.get("source_origin") == "national_supplement":
                report["national_supplements"] += 1
                mapped = shared_map.get(record.get("shared_national_source_id"), [])
                product_mapped = [id for id in mapped if by_id[id]["product"] in record.get("products", [])]
                if not product_mapped:
                    report["ambiguities"].append({"state": code, "id": record["id"], "reason": "National supplement has no matching shared product."})
                for id in product_mapped:
                    attach_record(by_id[id], record, code)
                entry["national_source_ids"] = unique(entry["national_source_ids"] + product_mapped)
                continue
            report["regional_entries"] += 1
            for product in unique(record.get("products", [])):
                if product not in PRODUCTS:
                    raise ValueError(f"Unsupported handoff product {product!r} on {record['id']}")
                converted = convert(record, code, product, date)
                matches = unique([id for key in sorted(candidate_keys(record, converted), key=repr)
                                  for id in index.get(key, [])])
                if len(matches) > 1:
                    # Prefer exact primary endpoint. Otherwise preserve detail by
                    # creating a new source rather than guessing among surveys.
                    exact = [id for id in matches if endpoint_key(by_id[id]["discovery"]["url"]) == endpoint_key(converted["discovery"]["url"])]
                    matches = exact if len(exact) == 1 else []
                    if not matches:
                        report["ambiguities"].append({"state": code, "id": record["id"], "product": product, "reason": "Multiple endpoint matches; preserved a separate record."})
                if matches:
                    id = matches[0]
                    report["deduplicated_products"].append({"state": code, "handoff_id": record["id"], "product": product, "catalog_id": id})
                else:
                    proposed = record["id"] + ("-" + product.replace("_", "-") if len(record.get("products", [])) > 1 else "")
                    id = new_id(proposed, code, set(by_id))
                    converted["id"] = id
                    if len(record.get("products", [])) > 1:
                        converted["name"] += " - " + PRODUCT_LABELS[product]
                    catalog["sources"].append(converted)
                    by_id[id] = converted
                    for key in identities(converted):
                        index.setdefault(key, []).append(id)
                    report["added_sources"].append(id)
                attach_record(by_id[id], record, code)
                entry["source_ids"] = unique(entry["source_ids"] + [id])
        # Include earlier detailed regional records as well as converted ones.
        for source in catalog["sources"]:
            regions = source.get("coverage", {}).get("regions", [])
            if code in regions or "US-" + code in regions:
                if source["id"] not in entry["national_source_ids"]:
                    entry["source_ids"] = unique(entry["source_ids"] + [source["id"]])
                if "US-" + code not in regions:
                    regions.append("US-" + code)
        states.append(entry)
    states.extend(copy.deepcopy(state) for code, state in old_states.items() if code not in seen_codes)
    catalog["states"] = sorted(states, key=lambda state: state["code"])
    extension = catalog.setdefault("research_handoff", {})
    extension["state_catalog"] = {
        "source_file": input_name,
        "attribution": "Research supplied by the user; this offline conversion does not reverify its claims.",
        "metadata": {key: copy.deepcopy(value) for key, value in handoff.items() if key != "states"},
    }
    report["final_source_count"] = len(catalog["sources"])
    report["added_source_count"] = len(report["added_sources"])
    report["deduplicated_product_count"] = len(report["deduplicated_products"])
    report["integration_counts"] = dict(Counter(source["integration"]["status"] for source in catalog["sources"]))
    # Existing sources may receive provenance/coverage links only.
    for before in original["sources"]:
        after = copy.deepcopy(by_id[before["id"]])
        after.pop("research_handoff", None)
        baseline = copy.deepcopy(before)
        baseline.pop("research_handoff", None)
        after["coverage"]["regions"] = baseline["coverage"]["regions"]
        if after != baseline:
            raise ValueError(f"Importer changed existing source behavior: {before['id']}")
    return catalog, report


def serialize(catalog: dict) -> str:
    result = json.dumps(catalog, ensure_ascii=False, indent=2, allow_nan=False) + "\n"
    if len(result.encode("utf-8")) > 2 * 1024 * 1024:
        raise ValueError("Merged catalog exceeds RidgeCast's 2 MiB loader limit")
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("input", type=Path, help="Original UTF-8 state research JSON")
    default_catalog = Path(__file__).resolve().parents[1] / "resources/sources/lidar_sources.json"
    parser.add_argument("--catalog", type=Path, default=default_catalog,
                        help="Baseline catalog (defaults to the bundled catalog)")
    parser.add_argument("--output", type=Path, help="Merged catalog destination; explicit overwrite only")
    parser.add_argument("--report", type=Path, help="Optional conversion report JSON")
    parser.add_argument("--check", action="store_true", help="Convert and check determinism without writing a catalog")
    args = parser.parse_args()
    if not args.check and args.output is None:
        parser.error("--output is required unless --check is used")
    if args.output is not None and args.output.resolve() == args.input.resolve():
        parser.error("--output must not overwrite the original research handoff")
    handoff, original = read_json(args.input), read_json(args.catalog)
    catalog, report = merge(handoff, original, args.input.name)
    output = serialize(catalog)
    # An import of the same research onto its own result must add no records.
    repeated, _ = merge(handoff, catalog, args.input.name)
    if serialize(repeated) != output:
        raise ValueError("Import is not idempotent")
    report["serialized_bytes"] = len(output.encode("utf-8"))
    report["idempotence_checked"] = True
    if not args.check:
        args.output.write_text(output, encoding="utf-8", newline="\n")
    if args.report:
        args.report.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8", newline="\n")
    print(json.dumps(report, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
