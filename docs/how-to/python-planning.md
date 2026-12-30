# Run RidgeCast from Python

Use Python 3.10 or newer, Rust and a platform build toolchain. From the
repository root, activate a virtual environment and run the following.

```text
python -m pip install maturin pytest jsonschema
python -m maturin develop --manifest-path crates/ridgecast-py/Cargo.toml --locked
python -m pytest crates/ridgecast-py/tests
python docs/how-to/python_planning.py
```

The example creates a disposable Coastal Backhaul lesson. In a notebook,
keep the directory alive until you close the network.

```python
from pathlib import Path
import ridgecast_py as rc

root = Path("coast-lesson")
path = rc.starter("coastal", root)  # choose a new directory
network = rc.Network(path, workspace=root)
print(network.link(1, 3)["forward"])
rows = network.coverage(node=1, resolution_m=100, range_m=2500)
```

Pass a trusted workspace for source settings and an optional separate
`cache_dir`. The extension works offline. Use one workspace per process
because some engine preferences and caches are shared. All calls are
synchronous. Heavy operations release Python's interpreter lock. A second
thread can call `network.cancel()` during a solve. Each network accepts
one operation at a time.

| Method | Result |
| --- | --- |
| `summary()`, `save(path, overwrite=False)` | Network counts or saved path. Saving requires a supported project extension. |
| `elevation(lat, lon)`, `terrain(lat, lon)` | Ground metres or a source and land-cover report. Missing elevation raises ValueError. |
| `link(source, target)` | Both directional budgets for two compatible node IDs. |
| `coverage(node=None, resolution_m=100, range_m=2500)` | Rows of latitude, longitude and margin in dB. None indicates unavailable data. Use `numpy.asarray(rows, dtype=float)`. Limit the estimate to 250,000 cells. |
| `viewshed(lat, lon, radius_m=2000, radius_cells=48, observer_m=10)` | Square grid side, row-major cells, ground metres and horizon angles. Cell codes 0 through 3 mean outside, unknown, hidden and visible. |
| `site_finder((west, south, east, north), resolution_m=250, range_m=1000, top=5)` | Ranked sites and counts. |
| `optimize(request)` | [Portfolio report](optimize-network-sites.md). Reuse the matrix by changing only constraints. |
| `resilience(kind="full_n_minus_one")` | Link solve and network failure analysis. Set a backbone node for the default analysis. |

Use `rc.Network(path, workspace)` again to load another project. For shape
and version details see [files and formats](../reference/files-and-formats.md).
