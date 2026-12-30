"""End-to-end tests exercise the installed extension against generated offline tiles."""
import json
import math
from pathlib import Path

import jsonschema
import pytest
import ridgecast_py as rc

SCHEMAS = Path(__file__).resolve().parents[3] / "resources" / "schemas"


def validator(name):
    schema = json.loads((SCHEMAS / f"{name}-1.0.schema.json").read_text(encoding="utf-8"))
    jsonschema.Draft202012Validator.check_schema(schema)
    return jsonschema.Draft202012Validator(schema)


@pytest.fixture(scope="module")
def network(tmp_path_factory):
    root = tmp_path_factory.mktemp("ridgecast") / "coast"
    path = rc.starter("coastal", root)
    return rc.Network(path, root)


def test_project_versions_and_copy(network, tmp_path):
    assert network.summary()["node_count"] == 9
    target = tmp_path / "copy.json"
    network.save(target)
    project = json.loads(target.read_text(encoding="utf-8"))
    validator("project").validate(project)
    for tag in ("0.4.0", "0.5.0", "1.0"):
        project.update(schema_version=tag, future={"active": True})
        source = tmp_path / f"project-{tag}.json"
        source.write_text(json.dumps(project), encoding="utf-8")
        loaded = rc.Network(source, tmp_path)
        copy = tmp_path / f"copy-{tag}.json"
        loaded.save(copy)
        saved = json.loads(copy.read_text(encoding="utf-8"))
        assert saved["future"] == project["future"]
        assert saved["schema_version"] == "1.0"
    project.update(schema_version="9.0")
    target.write_text(json.dumps(project), encoding="utf-8")
    with pytest.raises(ValueError, match="schema_version"):
        rc.Network(target, tmp_path)


def test_terrain_and_directional_links(network):
    assert math.isfinite(network.elevation(43.5, -78.5))
    assert network.terrain(43.5, -78.5)
    report = network.link(1, 3)
    assert report["frequency_mhz"] == 450
    assert report["forward"] and report["reverse"]
    assert network.link(2, 4)["frequency_mhz"] == 450.5
    with pytest.raises(ValueError):
        network.link(1, 2)


def test_coverage_and_viewshed(network):
    cells = network.coverage(node=1)
    assert len(cells) > 10
    assert any(margin is not None and margin > 0 for _, _, margin in cells)
    view = network.viewshed(43.5, -78.5)
    assert len(view["cells"]) == view["side"] ** 2
    assert 3 in view["cells"]


def test_site_finder(network):
    result = network.site_finder((-78.508, 43.494, -78.492, 43.506))
    assert result["distinct_candidates"] > 0


def test_optimize(network):
    request = {"inventory_nodes": [7, 8, 9], "range_m": 1200}
    report = network.optimize(request)
    validator("optimization").validate(report)
    assert report["portfolios"]
    assert network.optimize(request)["reused_matrix"]


def test_resilience(network):
    assert network.resilience()
    assert not network.cancel()


def test_input_errors_preserve_session(network):
    with pytest.raises(ValueError):
        network.elevation(math.nan, 0)
    with pytest.raises(ValueError):
        network.coverage(range_m=-1)
    with pytest.raises(ValueError):
        network.optimize({"candidate_count": 99999999})
    assert network.summary()["node_count"] == 9


@pytest.mark.parametrize("name", ["project", "bundle", "coverage", "site-finder", "optimization"])
def test_schema_rejects_wrong_version(name):
    schema = validator(name)
    assert list(schema.iter_errors({"schema_version": "7.0"}))
