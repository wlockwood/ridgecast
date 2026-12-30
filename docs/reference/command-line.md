# Command-line planning

Run one planning job from a terminal or script with `ridgecast-cli`. It uses the
same engine as the [MCP server](mcp-server.md). For a source build run
`cargo build --release --locked -p ridgecast-cli` in the repository root.
Use the executable in `target/release` in place of `ridgecast-cli` below.
Use `--help` for syntax and `--version` for the engine build.

## Try the tutorial network

These examples use the [SeattleNet sample](../../example-seattlenet.yaml).
The first command checks cached terrain and land cover around the candidate
area, including the search radius. Remove `--offline` to prepare missing
data if online access is permitted. Preparation may download large files.

```text
ridgecast-cli offline-prep --bounds -122.37,47.65,-122.34,47.68 --range 1000 --resolution 200 --offline
ridgecast-cli links example-seattlenet.yaml --offline --csv links.csv
ridgecast-cli analyze example-seattlenet.yaml --kind best_route --from "Phinney Hub" --to "Crown Hill Relay" --offline --json
ridgecast-cli coverage example-seattlenet.yaml --node "Phinney Hub" --range 1000 --resolution 200 --archive hub.rccov --offline
ridgecast-cli export example-seattlenet.yaml --format geotiff --archive hub.rccov --out maps --offline
ridgecast-cli site-finder --bounds -122.37,47.65,-122.34,47.68 --range 1000 --resolution 200 --frequency 915 --top 5 --offline
```

## Choose a command

| Command | What it does |
| --- | --- |
| `links NETWORK` | Solve enabled nodes and report directed links, including one-way pairs. `--csv FILE.csv` writes every closed direction with its model and noise information. A solve can return zero links. CSV requires at least one. |
| `coverage NETWORK` | Predict transmit coverage from all enabled nodes or one `--node` by ID or name with the default test receiver. Use `--project` alone to replay the saved desktop radio selection and grid. `--archive FILE.rccov` retains cells and input identity for later export. |
| `analyze NETWORK` | Recalculate links and run `--kind critical_nodes` by default. That check, `critical_links`, `backbone_connectivity` and `full_n_minus_one` require an authored backbone hub. For `best_route` or `independent_routes` use `--from` and `--to` with names or IDs. `--goal` accepts `fewest_hops`, `lowest_airtime`, `highest_reliability`, `strongest_weakest_hop`, `lowest_latency` or `hybrid`. Some goals require saved rate or delay inputs. |
| `export NETWORK --out DIR` | Recompute links for vector output when possible. Choose `--format geojson` (default), `kml` or `kmz`. For `geotiff`, supply a matching `--archive FILE.rccov`. Recalculate coverage if the network, model or cached source identity has changed. `--name STEM` sets the filename prefix. |
| `site-finder --bounds W,S,E,N` | Rank candidate sites for area coverage at `--frequency` MHz (default 915). Keep up to `--top` results (default 15). Check the assumptions and any early-stop reason in JSON. |
| `offline-prep --bounds W,S,E,N` | Prepare missing terrain and land cover for a Site Finder grid. `--check` or Work Offline limits this to a disk check. Inspect `ready`, `capped` and the individual dataset rows. A successful check can report missing data. |

Use west, south, east, north in decimal degrees with no date-line crossing.
The default grid spacing is 100 metres and the radius is 8,000 metres.
Use `--resolution` and `--range` in metres to adjust them. Finer spacing
increases work roughly fourfold when halved. The engine rejects excessive
workloads. Existing outputs require `--overwrite`. Input networks are read only.

## Caches and output

- `--cache-dir DIR` selects a separate cache and performance log.
  Otherwise the engine uses desktop cache preferences.
- `--workspace DIR` chooses a trusted folder for terrain and land-cover
  configuration. The default is the working directory. Either `--offline`
  or a saved Work Offline setting prevents downloads for the entire invocation.
  Missing elevation samples may still yield links using fallback heights.
  Coverage cells marked unavailable have unknown reception.
  See [model limitations](model-limitations.md).
- `--gpu` tries the supported compute paths. The default is CPU.
- `--json` emits one result or error object on standard output. Diagnostics
  go to standard error. Without this flag the command prints a short report.
  The CLI and MCP processes use exit codes 0 for success, 1 for run errors
  and 2 for argument errors. CLI cancellation with Ctrl-C requests a
  cooperative stop and returns 130 when the job reports cancellation.
  A completed file publication can still succeed if cancellation arrives late.
