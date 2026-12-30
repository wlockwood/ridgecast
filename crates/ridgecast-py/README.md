# RidgeCast for Python

From this directory in a Python 3.10+ virtual environment, run
`python -m pip install maturin pytest jsonschema`, then
`maturin develop --locked` and `python -m pytest tests`. To distribute
a wheel locally, use `maturin build --locked --release`.

```python
import ridgecast_py as rc
path = rc.starter("mountain", "mountain-lesson")
network = rc.Network(path, workspace="mountain-lesson")
print(network.summary())
print(network.link(1, 3))
print(network.coverage(node=1)[:3])
```

The engine runs offline. Use one trusted workspace per process. See the
[API and notebook guide](../../docs/how-to/python-planning.md) and
[example](../../docs/how-to/python_planning.py) for terrain queries,
viewsheds, Site Finder, network optimization and resilience. Network
optimization is experimental; verify its results.

This crate owns a separate Cargo workspace and lockfile. The main Rust
workspace has no dependency on Python, maturin or the extension.
