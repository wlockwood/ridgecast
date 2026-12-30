# Import a Radio Mobile network

Use this guide to turn a Radio Mobile CSV export into a RidgeCast network.
If you want an independent project, choose **File → New Network** first; otherwise, this
import merges the imported nodes and system profiles into the open network,
retaining any existing unrelated nodes while updating matching system profiles
and reporting any node-name collisions (this merge can be undone via **Edit → Undo**).

Validation completes before the import changes the open network. If any file or
coordinate is invalid, existing sites, system profiles and calculated links stay
as they were. A successful import that changes sites or radio profiles clears
old link calculations. Profiles with colliding names receive distinct IDs,
including when a source name already contains a disambiguating suffix.

Each CSV can contain up to 16 MiB. Keep IDs within 64 bytes and use unique
unit and system IDs. The importer rejects duplicate unit columns, truncated
records, nonfinite radio values, empty unit lists and more than 500,000
network assignments. Split larger exports by network.

1. Keep the matching `_Unit.csv`, `_System.csv`, and `_NetData.csv` files in the
   same directory. Their text before the suffix must match: for example,
   `seattlenet_Unit.csv`, `seattlenet_System.csv`, and `seattlenet_NetData.csv` form
   one valid set.
2. Optionally choose **File → Import → Target Group for Imports** to pre-select
   group(s) for the imported units.
3. Choose **File → Import → Radio Mobile Units (CSV)…**.
4. Select the `_Unit.csv` file. RidgeCast locates the two required companions
   beside it. If `_Network.csv` shares the prefix, RidgeCast also uses it for
   visible network membership and to choose a system when a site is in more
   than one network.
5. After the import finishes, review any collision or validation messages and
   optionally assign the newly added nodes to an existing or new node group
   (including **Use File Name**) in the **Radio Mobile Import** dialog.
6. Choose **View → Fit to Active Nodes** and inspect the imported sites.
7. Save the result with **File → Save As…** before making extensive edits.

Select two nodes to confirm that their system assignments and link parameters
produce a plausible result. Compare frequency, antenna height, transmit power,
and the resulting fade margin with the original design; imported data is
planning input, so validate RF assumptions independently.

If RidgeCast reports missing files, compare the complete filename prefix and
extension of all three required files. To try an import first, use the
SeattleNet sample:
[Units](../../example-rm-imports/seattlenet_Unit.csv),
[Systems](../../example-rm-imports/seattlenet_System.csv),
[NetData](../../example-rm-imports/seattlenet_NetData.csv), and
[Network](../../example-rm-imports/seattlenet_Network.csv). Packaged builds
include them in `docs/example-rm-imports/`. Keep the four files together with
their original names. SeattleNet uses fictional radio sites and settings in
northwest Seattle; the same network is in `example-seattlenet.yaml`, used by
[Plan your first network](../tutorials/plan-your-first-network.md).

For the exact columns read, how a unit's system and nets are chosen, and what
happens when a node already exists, see
[Import formats and limits](../reference/import-formats.md#radio-mobile-csv).
