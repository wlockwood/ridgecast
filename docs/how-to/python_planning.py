"""Run this exercise with the installed ridgecast-py wheel."""
from pathlib import Path
from tempfile import TemporaryDirectory

import ridgecast_py as rc


def main():
    with TemporaryDirectory() as scratch:
        root = Path(scratch) / "coast"
        path = rc.starter("coastal", root)
        network = rc.Network(path, root)
        print(network.summary())
        print("Ground (m)", network.elevation(43.5, -78.5))
        print("Forward budget", network.link(1, 3)["forward"])
        print("Coverage rows", len(network.coverage(node=1)))
        print("Visible cells", network.viewshed(43.5, -78.5)["cells"].count(3))
        sites = network.site_finder((-78.508, 43.494, -78.492, 43.506))
        print("Candidates", sites["distinct_candidates"])
        report = network.optimize({"inventory_nodes": [7, 8, 9], "range_m": 1200})
        print(report["summary"])
        print(network.resilience())
        network.save(root / "copy.json")
        del network


if __name__ == "__main__":
    main()
