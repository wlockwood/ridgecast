"""Generate the RidgeCast 1.0 interchange schemas using only the standard library."""
import argparse
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1] / "resources" / "schemas"
NUMBER = {"type": "number"}
POSITIVE = {"type": "number", "exclusiveMinimum": 0}
TEXT = {"type": "string"}
FLAG = {"type": "boolean"}
COUNT = {"type": "integer", "minimum": 0}
ID = {**COUNT, "maximum": 4294967295}
OBJECT = {"type": "object"}
LAT = {**NUMBER, "minimum": -90, "maximum": 90}
LON = {**NUMBER, "minimum": -180, "maximum": 180}
POINT = {"lat": LAT, "lon": LON}


def record(required="", **properties):
    result = {"type": "object", "properties": properties}
    if required:
        result["required"] = list(properties) if required == "*" else required.split()
    return result


def optional(schema):
    return {"anyOf": [schema, {"type": "null"}]}


def array(item, **limits):
    return {"type": "array", "items": item, **limits}


def fields(keys, value=NUMBER):
    return dict.fromkeys(keys.split(), value)


def contract(name, required, **properties):
    return {
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": f"urn:ridgecast:{name}:1.0",
        "title": f"RidgeCast {name} 1.0",
        **record("schema_version " + required, schema_version={"const": "1.0"}, **properties),
    }


def project():
    access = {"oneOf": [{"const": "Open"}] + [
        {**record("*", **{kind: COUNT}), "additionalProperties": False}
        for kind in ("Ctcss", "Dcs", "Dmr", "P25")
    ]}
    radio = record(site=optional(ID), follow_peer=FLAG, locked=FLAG,
                   frequency_hz=optional({"type": "integer", "minimum": 20000000, "maximum": 6000000000}),
                   access=optional(access))
    radio["additionalProperties"] = False
    node = record("id lat lon", **POINT, id=ID, name=TEXT, enabled=FLAG, hidden=FLAG,
                  node_type={"enum": ["User", "Repeater", "Marker"]}, radio=radio,
                  system_id=optional(TEXT), groups=array(TEXT),
                  attributes={**OBJECT, "additionalProperties": TEXT},
                  **fields("antenna_height_agl antenna_azimuth_deg tx_power_dbm antenna_gain_dbi rx_sensitivity_dbm", optional(NUMBER)))
    link = record("*", source_id=ID, target_id=ID, path_loss_db=NUMBER, snr_db=NUMBER, rsl_dbm=NUMBER)
    workspace = record(selected_nodes=array(ID), selection_order=array(ID), test_node=node,
                       algorithm={"enum": ["VertexGrid", "RadialSweep"]}, land_cover=OBJECT)
    config = record(coverage_workspace=optional(workspace), coverage_range_m=POSITIVE,
                    coverage_hex_resolution_m=POSITIVE, vector_overlays=array(OBJECT))
    return contract("project", "nodes links", nodes=array(node), links=array(link),
                    frequency_mhz=POSITIVE, next_node_id=ID, config=config,
                    systems={**OBJECT, "additionalProperties": OBJECT},
                    groups={**OBJECT, "additionalProperties": record("id name", id=TEXT, name=TEXT)},
                    coverage_hex_resolution_m=optional(POSITIVE), coverage_range_m=optional(POSITIVE))


def coverage():
    digest = {"type": "string", "pattern": "^[0-9a-f]{64}$"}
    provenance = record("network_sha256 model_data_sha256 transmitters propagation direction receiver application_version",
                        network_sha256=digest, model_data_sha256=digest, transmitters=array(OBJECT),
                        propagation=OBJECT, receiver=OBJECT, application_version=TEXT,
                        direction={"enum": ["TxCoverage", "RxCoverage", "TwoWayCoverage"]})
    return contract("coverage", "version session_id cells resolution_m range_m snr_good snr_fair snr_marginal merge_mode node_ids created_unix provenance",
                    version={"const": 1}, session_id=TEXT, cells=array(OBJECT), resolution_m=POSITIVE,
                    range_m=POSITIVE, snr_good=NUMBER, snr_fair=NUMBER, snr_marginal=NUMBER,
                    merge_mode={"enum": ["MaxFadeMargin", "BestUnit", "Redundancy", "UniqueCoverage"]},
                    node_ids=array(ID), created_unix=COUNT, bounds=optional(OBJECT), provenance=provenance)


def optimization():
    score = record("*", hops=COUNT, **fields("covered backup strong cost worst_loss area_km2 people"))
    contribution = record("*", index=COUNT, bridge=FLAG,
                          **fields("unique_km2 unique_people backup_weight lost_without_site"))
    edge = record("*", a=COUNT, b=COUNT, forward_db=NUMBER, reverse_db=NUMBER)
    gained = array({"type": "array", "prefixItems": [LAT, LON], "minItems": 2, "maxItems": 2})
    portfolio = record("*", objective=TEXT, after=score, sites=array(contribution), gained=gained,
                       links=array(edge), **fields("added_weight added_km2 added_people"))
    location = record("*", **POINT, id=TEXT, index=COUNT, existing=FLAG, config=COUNT,
                      cost=NUMBER, height_m=optional(NUMBER), azimuth_deg=optional(NUMBER))
    return contract("optimization", "before portfolios locations demand_count candidate_configurations backbone_links resolution_m preparation_ms solver_ms verification_ms summary",
                    before=score, portfolios=array(portfolio), locations=array(location), summary=TEXT,
                    **fields("demand_count candidate_configurations backbone_links", COUNT),
                    **fields("resolution_m preparation_ms solver_ms verification_ms"))


def schemas():
    results = array(record("lat lon score count_good count_fair count_marg count_none resolution_m",
                           **POINT, score=NUMBER, base_score=NUMBER, resolution_m=POSITIVE,
                           **fields("count_good count_fair count_marg count_none count_unavailable", COUNT)),
                    maxItems=500000)
    return [
        project(), coverage(), optimization(),
        contract("site-finder", "version resolution_m results", version={"enum": [1, 2]},
                 resolution_m=POSITIVE, results=results, overlay_results=results,
                 assumptions=optional(OBJECT), display_suppression=optional(OBJECT)),
        contract("bundle", "version network assumptions referenced_layers", version={"const": 1},
                 network={"const": "network.json"}, referenced_layers=array(TEXT),
                 assumptions=record("propagation site_finder terrain", propagation=OBJECT,
                                    site_finder=OBJECT, terrain=OBJECT, land_cover=OBJECT)),
    ]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    check = parser.parse_args().check
    if not check:
        ROOT.mkdir(exist_ok=True, parents=True)
    for schema in schemas():
        name = schema["$id"].split(":")[2]
        path = ROOT / f"{name}-1.0.schema.json"
        output = json.dumps(schema, indent=2) + "\n"
        if check:
            if path.read_text(encoding="utf-8") != output:
                raise SystemExit(f"Out of date: {path}")
        else:
            path.write_bytes(output.encode("utf-8"))
