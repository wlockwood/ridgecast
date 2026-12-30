# Create and configure a network

Large network calculations can be saved before they finish. The project's
[partial link cache](../concepts/link-result-cache.md) retains passing,
below-margin, and pruned outcomes separately; unknown directions resume on open.

Use this guide to build a RidgeCast network from manually placed sites.

To start over, choose **File → New Network**. If the current network has unsaved
changes, choose **Save** to save it before continuing, **Discard Changes** to continue
without those changes, or **Cancel** to keep working. A canceled file chooser or
failed save keeps the current network open.

1. Open RidgeCast. A separate working directory is optional if you want to
   isolate [workspace settings](../reference/files-and-formats.md).
2. Pan or zoom to the planning area.
3. Open **Settings → Network Frequency…** and type the frequency in MHz, for
   example `910.525`. The range display shows whether the selected propagation
   model supports that frequency.
   Choose **Edit → Radio Systems Manager** to name a profile and set its
   transmit power, antenna gain, and antenna height. Switch to **Advanced** at
   the top right to set system loss, receiver sensitivity, height reference,
   and antenna pattern. See [receiver assumptions](../concepts/link-budget-and-noise.md)
   for bandwidth and noise figure. Set the project's **Default evaluation radius** in
   **Coverage**.
4. Right-click the map and choose **Add Node Here**. For a known latitude and
   longitude, use **Add Node at Coordinates…** in the empty **Network** panel
   or from **Edit**. Enter the coordinates in decimal degrees or
   degrees-minutes-seconds format like `45°57'10.00"N 123°56'18.73"W`.
   Use **Edit → Bulk Add Nodes by Coordinates…** to extract multiple nodes from
   spreadsheets, coordinate lists, or logs using column mappings or patterns.
   Coordinate entry selects and centers the new node with nearby geographic
   context; bulk entry selects and fits the positions of all newly added nodes.
   Both retain enough surrounding terrain to orient yourself.
5. Double-click the site on the map, or select it and click **Edit selected…**
   in Network. In **Site Parameters**, name the node, assign its system, and
   enter any site-specific overrides.
6. Repeat for the remaining sites.
7. Select two nodes and inspect the provisional or calculated path before
   committing to long coverage or network-analysis runs. Follow [Evaluate a
   radio link](evaluate-a-radio-link.md) to open and interpret its profile.
8. To run network-health analyses, mark one or more central sites as **Backbone
   Hub** in **Site Parameters**, then switch to **Advanced** for analysis. A hub is a
   site or gateway the rest of the network is expected to reach.
9. Choose **File → Save** and select a JSON or YAML destination.

A **system** is the shared radio configuration; nodes inherit its values until
you enter a site-specific override. All systems in a RidgeCast network use that
network's single frequency. Start with values from the radio and antenna
datasheets: frequency in MHz, power in dBm, antenna gain in dBi, antenna height
above ground in metres, and losses in dB. If you do not yet have real equipment
values, use the tutorial's sample network to learn the workflow rather than
treating defaults as a deployable design.

If your sites already live in a spreadsheet, paste the rows in **Bulk Add Nodes
by Coordinates…** and choose **Table Columns**. RidgeCast suggests mappings
for headers such as **Name**, **Latitude**, **Longitude**, and **System**. Set
extra columns such as **Point of contact** to **Custom attribute**. Review the
preview before choosing **Add Nodes**. See [Table columns and custom
attributes](../reference/controls-and-shortcuts.md#table-columns-and-custom-attributes).

Use multi-selection and **Edit `<N>` Nodes…** to apply the same change to several
sites as one undoable operation. Use marker nodes for annotations that should
not participate in RF calculations. For a comprehensive walkthrough of antenna
overrides, directivity, tilt, range circles, and bulk editing, see
[Configure network nodes](configure-network-nodes.md).

**Control+Z** walks back any of it - node edits, system changes, the network
frequency, an import. See
[Undo and redo](../reference/controls-and-shortcuts.md#undo-and-redo) for what
the history covers and for the few operations that clear it.

## Save and recover your work

Online networks save completed edits and workspace changes to a working
file. See [Edit, save, and sync](share-an-online-network.md#edit-save-and-sync)
for that workflow. The steps below cover local JSON and YAML projects.

Choose **File → Save** (**Control+S**) to save to the current project file. The
first Save of an untitled network asks for a location. **Save As…**
(**Control+Shift+S**) asks for a different destination. The file chooser and
writing run in the background; wait for the save to finish before relying on
the file as your latest copy. Edits made while saving remain unsaved if they
were not in the snapshot being written.

If another editor or RidgeCast window changes or deletes the open file, Save
opens **Project File Changed**. **Save Copy** keeps your edits in another file.
**Reload** opens the version on disk after the usual unsaved-changes decision.
**Overwrite** writes your open network over the version shown in the prompt,
or recreates a missing file. If the file changes again, RidgeCast asks again.
**Cancel** keeps the current network open. These choices also apply when you
save before switching networks or quitting.

The window title adds `*` when the document has unsaved changes. The status bar
shows **Unsaved changes**, **Saving…**, **Saved**, or **Save failed**; a new empty
network shows **Untitled**. Undoing edits back to the last saved content clears
the unsaved state. Calculated links alone do not count as an authored edit.
Selecting sites only views the network: the selection is saved with your next
save, but changing it counts as unsaved only when the selection now shown had
its coverage newly calculated rather than loaded from the coverage cache.

The next time you start RidgeCast it reopens the network you had open last,
taking the newest entry in **File → Recent Networks** that still exists on disk.
If that file has been moved or deleted, the next surviving entry is used; if it
exists but cannot be read, startup reports the error instead of quietly opening
a different network.

RidgeCast also writes separate per-document recovery snapshots in the
[recovery directory](../reference/files-and-formats.md#recovery-snapshots).
**Recovery saved** means a local snapshot was written. It can appear alongside
**Saved** when RidgeCast checkpoints calculated link data. **Unsaved changes**
indicates edits still waiting to be saved to the project file.

Each open copy has its own snapshot, even when two windows opened the same
project. RidgeCast skips snapshots in use by another window. If that window
crashes, start RidgeCast again to find the abandoned copy. Only one window
can recover it at a time. If a listed snapshot has changed since startup,
RidgeCast leaves it alone. Restart to see what is still available.

After an interrupted session, **Recover Unsaved Work** lists retained snapshots
with their original file path, if any, and capture time. Choose **Recover** to
open a snapshot as unsaved work, inspect it, and Save or Save As to preserve it.
Use **Save As** with a new filename to keep both the original and recovered copy.
Recovery itself leaves the original project file unchanged. **Discard Recovery**
deletes that snapshot. If the deletion fails, use **Retry discard** on its entry.
**Later** keeps snapshots for another time. Reopen the list
with **File → Recover Unsaved Work…**. Recovery can lag the latest edit; check
the recovered content before discarding backups.

The same **Save / Discard Changes / Cancel** decision protects **Open Network…**,
**Recent Networks**, **Quit**, the window close button, update installation,
and imports that replace the document. Live node and system edits are included
in the check. Open checks for unsaved work after you choose a file. Bundle
import checks when you choose **Open project** after extraction. Changes arriving
during a save are checked again before continuing.
A failed load or canceled choice retains the current document. **Closing RidgeCast…**
appears while the app finishes background cleanup and writes pending preferences.

If the network runs out of internal node identifiers, choose **Compact Now** in
the node ID warning and retry the add or import. Compaction renumbers internal
identifiers to free space for new nodes.

To use an online node source, switch to **Advanced** and choose **File → Import
→ Nodes from Online Sources…**. The import downloads before replacing anything. You can pick existing groups or enter new semicolon-separated group names in **Node Sources** or in the **Importing Nodes** preview window before clicking **Use Imported Network**. Existing network groups carry over,
and all imported nodes receive the selected groups. Check **Importing Nodes**
for failed or skipped sources before accepting a partial import. After resolving
unsaved work, the network switches to the accepted sites. Failed or empty
imports keep the current network, as does canceling replacement.

For file imports (**File → Import → Merge Network…**, **Radio Mobile Units (CSV)…**, and **Legacy Site List…**), you can pre-select target group(s) under **File → Import → Target Group for Imports** beforehand and/or pick existing groups, enter new group names, or click **Use File Name** in the post-import confirmation dialog.

## Merge another RidgeCast network into this one

Choose **File → Import → Merge Network…** and pick a `.json`,
`.yaml`, or `.yml` network file. Its nodes are added to the network you already
have open, rather than replacing it.

A merge only ever adds:

- A bound site matches its exact inventory source and external ID, even after
  a rename. Resolve duplicate keys before merging. Use
  [inventory refresh](configure-network-nodes.md#refresh-a-local-inventory)
  to update matched sites. Unbound nodes match other unbound nodes by name.
  Rename either unbound node before merging if you want both.
- Node identifiers are renumbered on the way in, so the two files cannot
  collide. Antenna azimuth locks follow the renumbering; a lock aimed at a node
  that was not imported is dropped, and that antenna falls back to its stored
  azimuth.
- System profiles the imported nodes use come along too. If the open network
  already has a different system under the same ID, the incoming one is added
  beside it as `<name> (imported)` and its nodes are pointed at that copy.
- Node groups defined in the incoming file and node group memberships come along
  too: incoming groups matching an existing name merge seamlessly, while
  colliding IDs with different names receive a unique identifier. In the **Network
  Import** report dialog (or beforehand under **File → Import → Target Group for
  Imports**), you can also assign all newly merged nodes to an existing or newly
  created group (including a one-click **Use File Name** suggestion).
- The open network keeps its own operating frequency, color and Best Unit
  thresholds, and coverage defaults. The imported nodes are modeled on them,
  and the report says so when the incoming file planned on another frequency.

A report afterwards lists what was added, what was already present, and anything
that had to be renamed. Links are recalculated against this network's settings.
The whole merge is a single undo step.

If you edit the document while a merge is being prepared, RidgeCast retains
your edits and asks you to retry the import against the current network.

See [Nodes and systems](../reference/nodes-and-systems.md) for inheritance,
directional antennas, and node behavior, and
[Coordinate entry](../reference/controls-and-shortcuts.md#coordinate-entry)
for accepted coordinate formats and hemisphere rules.

## Save and review build alternatives

Use **Analysis → Planning → Compare Builds… → Saved alternatives** in a local
project. For a shared project, export a local copy first. Give the option a
name. Record the constraint that matters most and why you picked it.

1. Select a current [comparison row](../reference/network-analysis.md#compare-builds)
   and choose **Save build row**. Every proposal outside that row will be
   disabled on Apply. Or keep Site Finder open, select a
   [verified row](find-and-validate-a-site.md#verify-pinned-finalists) and
   choose **Save Full CPU row**. Selected scan pins become new repeaters.
   If a pin needs a new calibrated system, create that system and verify a
   manual pin first.
2. To propose your own changes, use **Add repeater** or select one site on
   the map and choose **Edit selected site**. Set latitude and longitude in
   degrees, enabled state, optional antenna height in metres and the project
   radio system. Existing radio overrides and height references still apply.
   Move all radios sharing a physical site together. Choose **Save draft**.
3. Select any saved name to load its notes. Edit the name or reasons and
   choose **Rename** to keep them. **Duplicate** gives the same edits and
   original baseline a separate identity. **Compare** shows each saved
   difference and rationale. **Remove** frees a slot without changing any
   sites. Undo restores the option with its original name, reasons and ID.
   Use **File → Save** to keep the options on disk.
4. Choose **Review changes**. Check expected and proposed settings and
   assigned IDs. Review, clipboard exports and **Cancel** leave pending
   editor gestures and undo and redo history alone. **Apply** rechecks
   the base, commits the changes together and starts recalculation. **Undo**
   and **Redo** cover the whole application. Use **File → Save** separately.
   If the base changed, review the conflicts. Undo the conflicting edit,
   reopen the original base or create a fresh option on the new network.
   Renaming or duplicating a stale option cannot make it current.

### Take a decision away without applying it

During review, **Copy decision sheet** exports JSON with reasons, assumptions,
changes and omissions. Keep the matching verified row selected in Site Finder
to include independent Full CPU gains and losses. They are relative to a
baseline excluding every pin. A comparison score alone cannot verify service.
After reopening a project, verify the finalists again to refresh the evidence.
The sheet labels historical or mismatched reports and omits their service
totals. An unrelated radio change can affect service even if the proposed
edits are identical.

**Copy frozen network** exports a standalone JSON project with the proposed
nodes. It excludes inventory source and ID bindings, computed links and
the alternatives catalog. The original project keeps its bindings. Paste it into
a new file and check referenced layer paths. Both clipboard exports can
contain sensitive locations and settings. Neither operation applies edits.

For a desktop [traffic simulation](analyze-packet-delivery.md#traffic-simulation),
pin a completed run as the baseline and compare the edited network with the
same traffic. The baseline retains its original directional radio paths.

For a paired [MCP simulation](../reference/mcp-server.md#traffic-simulation),
prepare two complete scenario artifacts, one from each network. Record the
stable ID mapping, active radios, roles, profile identities, channel and power
for each. Recalculate directional path evidence for the exact placements
and assignments in each variant. Use identical messages, recipients, timing,
observation windows and paired seeds. Verify each artifact against its own
SHA-256. A frozen network alone supplies neither the traffic nor the
propagation evidence required by the headless simulation comparison.

### Rehearse a three-planner decision

Give three planners the same offline project, two willing hosts, a kit
budget and a service objective. Before revealing scores, have each person
independently record their choice, constraints and start time. Show all
feasible singles and the pair, then verify the original choice and highest
feasible challenger independently on the same grid. Retain the single-site
workflow if pairs are disabled. Save each person's reasons, elapsed time,
disagreements and missing objectives with their option. Export a decision
sheet for each verification. Count a changed deployment decision only when
the planner changes their pick and explains why. An increased scan score
alone does not count.
