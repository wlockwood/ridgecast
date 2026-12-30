# Estimate end-to-end packet delivery probability

Packet Delivery analysis estimates the **one-way** probability that a packet transmitted from any location on the map (or from an existing node) is successfully received across your repeater network, at a single target coordinate or node, or inside a target circle drawn on the map.

In the overlays and statistics below, a **hexel** means one cell of RidgeCast's global hexagonal coverage grid.

For scheduled check-ins, interference and acknowledgements, jump to
[Traffic Simulation](#traffic-simulation). The probability analysis keeps
its own settings and results when you switch tools.

---

## Before you start (prerequisites)

- In either mode, open **File → Export → Analysis Results → Packet Delivery
  Results…**. Advanced also offers **Analysis** menu and map shortcuts.
- **Calculate links first for Existing Node origins and multi-hop relaying:** Packet Delivery runs from an immutable snapshot of your network captured when you click **Run Packet Delivery**.
  - **Map Point origin without calculated links:** Stage 1 evaluates directional terrain profiles from your chosen point directly, and reachable repeaters still cover Stage 3 hexels/targets — only Stage 2 repeater-to-repeater relaying is absent until links are calculated.
  - **Existing Node origin or multi-hop relaying:** Calculate links first so the
    run has one-way link results for both directions where available. In Basic,
    use **Settings → Recalculate All Links & Coverage**. In Advanced, choose
    **Analysis → Recalculate → All Links**. Recalculate after changing terrain,
    land cover, or noise inputs. An existing User or Repeater can still produce
    its own coverage area or a direct Single Point result without calculated links.
- **Mark relay sites as Repeaters:** Only enabled **Repeater** nodes forward packets onward in Stage 2 (set a node's type to **Repeater** in its edit dialog). **User** nodes (the default type for handhelds/clients) can act as the transmitting Origin or receive packets as destinations, never forward them onward. Disabled nodes and **Marker** nodes never participate in link or relay calculations.
- **No pre-computed Coverage run required:** **Network-Wide Map** and **Target Circle** reuse compatible per-radio TX coverage grids when available and calculate missing grids in the background using your configured **Coverage Range** (`Coverage` panel and per-node range overrides). The target receiver, grid resolution, propagation settings, and other coverage inputs must match for reuse. The modeled global obstruction option currently prevents coverage cache reuse. Their final-hop margins use the same noise assumptions as ordinary Coverage; ingress and relay links use their own directional link calculations. **Two-Point: Single Point**, by contrast, evaluates point-to-point directional RF links to the target directly without clipping repeaters by **Coverage Range**.
- **Standalone settings (not `Analysis Results`):** Packet Delivery opens its own workbench window (separate from **Analysis Results**) and uses its own policy controls under **Grid & Link Reliability Settings**, rather than `Analysis Results → Assumptions`. It is always **one-way** (TX Origin → RX Target/Hexel) and ignores `Service requires` (`two-way` / `uplink` / `downlink`).
- **Companion guide behavior:** Click the **Guide** button in the top-right corner of the Packet Delivery window to open its companion guide on demand (unlike older tools, it does not pop open automatically on first launch).

---

## When to use each scope

In either mode, open the workbench from **File → Export → Analysis Results →
Packet Delivery Results…**. In Advanced you can also choose **Analysis →
Packet Delivery…**, **Analysis → Routes → Packet Delivery…**, or right-click
the map and choose **Packet Delivery**. Choose one of three analysis scopes
at the top of the window:

| Scope | Question it answers | Map output |
| --- | --- | --- |
| **Network-Wide Map** | If I transmit from this point or node, what is my chance of delivery at every covered hexel across the network? | Optional probability hexel overlay across reachable repeaters' coverage footprints |
| **Two-Point: Single Point** | What is my combined chance of reaching one specific point or existing node (via repeaters and optional direct path)? | Origin and target markers, Stage 1 ingress rays, direct ray, and per-repeater results |
| **Two-Point: Target Circle** | Across all hexels inside an area I draw on the map, what is the average and distribution of delivery probability? | Optional probability hexel overlay within the circle, including evaluated cells at `0%` |

---

## How the three-stage model works

RidgeCast splits packet delivery into three sequential stages:

### Stage 1 — Origin ingress (`p0`)

First, RidgeCast evaluates whether nearby enabled nodes hear the initial transmission from your **Packet Origin (TX)**.

- **Map Point Origin:** You configure a synthetic transmitting radio (defaulting to a `User` client radio profile) at any chosen latitude and longitude. RidgeCast evaluates directional terrain, clutter, and ambient-noise link budgets (configured under **Settings → Ambient Noise Settings**) from that point to eligible enabled radio nodes in the snapshot. Because a virtual client point has type `User`, Stage 1 evaluates links from it to enabled **Repeater** nodes (`User`-to-`User` and `Marker` pairs are excluded in Stage 1; in **Single Point** mode, check **Include direct Origin -> Target path** if you also want direct point-to-point reception).
- **Existing Node Origin:** Choosing **Existing Node** switches off the virtual Map Point coordinates and TX radio preset sliders, using the selected project node's own location and radio equipment profile instead. Stage 1 reads the pre-calculated snapshot link margins from that node to its enabled compatible neighbors (note: `User`-to-`User` links do not exist in the snapshot, while an existing `Repeater` Origin can reach both nearby `Repeater` nodes and adjacent `User` nodes in **Nodes & Ingress**).

Each directional fade margin `margin_dB` above the receiver's effective noise floor is converted into a single-hop packet success probability `p` using the logistic curve:

```text
p = 1 / (1 + exp(-steepness * (margin_dB - midpoint_dB)))
```

With the default parameters (`midpoint_dB = 3.0 dB`, `steepness = 1.0`), a link right at `0.0 dB` margin has `4.7%` single-hop success, `+3.0 dB` margin gives `50.0%`, and `+5.0 dB` gives `88.1%`. The raw curve reaches `99.9%` at `+10.0 dB`, but the default **Max Hop Success** cap holds every hop to `99.0%`, so `+10.0 dB` and above all report `99.0%`. Three settings under **Grid & Link Reliability Settings** bound usable hops:

For a map scope, use **Draft**, **Planning**, or **Detailed**, or type a
**Requested cell radius**. If a target circle needs larger cells to fit the
grid limit, RidgeCast shows both the requested and effective sizes.

- **Min Fade Margin (dB)** (default `0.0 dB`): Physical fade-margin floor. Any link below this margin becomes `0%` (eliminating negative-margin links that would otherwise still get a small non-zero value from the smooth logistic curve tail).
- **Min Hop Success (%)** (default `0.0%`, range `0` to `99`): Probability floor. Any link whose logistic success falls below this percentage becomes `0%`, regardless of where `midpoint_dB` and `steepness` are set.
- **Max Hop Success (%)** (default `99.0%`, range `50` to `100`): Probability ceiling. It caps every radio hop, including the ingress hop and the final hop to the target, to allow for losses beyond the predicted fade margin. Because each hop is capped, long routes and Stage 2 and Stage 3 results are slightly lower than the uncapped curve would give. Set `100%` to use the uncapped curve, then rerun Packet Delivery.

### Stage 2 — Relay graph reachability (`P_node`)

Next, packets propagate from Stage 1 receivers across the pre-calculated snapshot links:

- **Origin self-reachability:** When Origin is an **Existing Node**, that node starts with `P_node(Origin) = 1.0` (`100%`) at `0` hops and transmits onto its snapshot links.
- **Who forwards packets:** Only enabled **Repeater** nodes relay onward (`User` nodes receive `P_node` as non-relaying destinations without forwarding to downstream nodes).
- **Exact conditioning on shared links and cycles:** When downstream paths share an upstream bottleneck link (for example, two relays depend on the same ingress repeater) or form cycles between repeaters, naive path multiplication overstates delivery probability. RidgeCast computes exact edge-conditioned `s-t` reachability (parallel and series reductions, disjoint component splitting, and recursive edge pivoting) so shared bottlenecks are counted once and cycles never inflate probability.
- **Weak paths count.** All links accepted by your hop settings are eligible.
  Several individually unlikely paths can contribute to a meaningful chance
  of reception.
- **Simulated estimate (`*`).** If an exact calculation reaches the factoring
  step or recursion limit, which happens on dense meshes, RidgeCast instead
  simulates 100,000 deliveries over the same links and reports the fraction
  that arrived. The simulation uses a fixed seed, so the same network always
  gives the same answer. The result is a best estimate, not a bound: it is
  typically within `0.3` percentage points of the exact value, and no more
  likely to be high than low. **Nodes & Ingress** marks these node estimates
  with `*`. **Summary** labels a Single Point result that was simulated as
  **about** the reported percentage.

### Stage 3 — Final delivery from covering repeaters

For **Network-Wide Map** and **Target Circle**, RidgeCast tracks which repeaters
receive the same packet together. For each possible set of receiving repeaters
`S`, it combines their final hops to the target radio at hexel `h`.

```text
P_hex(h) = sum over S of P(S) * [1 - product over r in S of (1 - p_{r -> h})]
```

With up to eight uncertain directed relay or ingress links, the map evaluates
every possible outcome. Larger graphs share 2,048 fixed-seed simulated outcomes
across the map. The sampling standard error for an individual cell is at most
about 1.1 percentage points before applying the strongest individual
contribution as a floor. A cell covered by one relay uses that relay's Stage 2
chance times its final-hop chance directly. The Summary identifies the map
method. Per-repeater contributions show the chance through that repeater alone.

In **Two-Point: Single Point** mode:

- The target is the endpoint of the delivery graph, even if you select an
  existing repeater. RidgeCast calculates the chance of at least one complete
  relay path succeeding and counts each shared link once.
- When **Include direct Origin -> Target path** is checked, RidgeCast evaluates
  the direct hop `p_{Origin -> Target}` and combines it with delivery through
  intermediate repeaters:
  ```text
  P_total(B) = 1 - (1 - P_via_repeaters(B)) * (1 - p_{Origin -> B})
  ```
- Turning this option off gives the estimate through intermediate repeaters.
  Area and network-wide scopes include the reach of the originating radio when
  it is an existing node.

---

## Worked numerical example

Suppose you transmit from a trailhead (`Map Point` Origin) with a **Pocket Node** (`22 dBm`, `0 dBi`, `1 m` AGL, `0 dB` system loss) toward a valley served by four repeaters:

1. **Stage 1 (Ingress):** Only `R1` passes the hop policy, with `+4.39 dB` directional fade margin. The default logistic model gives it `1 / (1 + exp(-(4.39 - 3.0))) ≈ 0.80` (`80.0%`).
2. **Stage 2 (Relay reachability with a shared bottleneck):** `R1` reaches both `R2` (`90%`) and `R3` (`70%`), and both `R2 -> R4` (`60%`) and `R3 -> R4` (`50%`) close:
   - Conditioning on `O -> R1` succeeding (`0.80`), the downstream branches combine as `1 - (1 - 0.90 * 0.60) * (1 - 0.70 * 0.50) = 1 - (0.46 * 0.65) = 0.701`.
   - Multiplying by the shared ingress link gives `P_node(R4) = 0.80 * 0.701 = 56.08%` (`56.1%`), avoiding the inflated `59.1%` you would get by treating `O -> R1 -> R2 -> R4` and `O -> R1 -> R3 -> R4` as independent paths.
3. **Stage 3 (Final delivery):** Suppose both `R1` and `R4` have a 50% final hop to the valley receiver.
   - All three scopes first require the shared 80% ingress to `R1`. Given that ingress, the receiver can be reached by `R1` at 50% or by `R4` at `0.701 * 0.50`. For these final-hop probabilities, delivery is `0.80 * (1 - (1 - 0.50) * (1 - 0.701 * 0.50))`, or **54.0%**.

---

## Step-by-step workflows

### Network-Wide Map

1. Open **Analysis → Packet Delivery…** and select **Network-Wide Map**.
2. Configure **Packet Origin (TX)**:
   - For **Map Point**, choose **Pick on Map**, enter **Lat** and **Lon**, paste a coordinate pair, or use **Packet Delivery → Set as Packet Origin** from the empty-ground context menu. Configure the origin radio with a preset or enter its TX power, gain, height, and loss. Press **Esc** to cancel map picking.
     A fresh workbench starts with a custom Map Point radio at 22 dBm, 0 dBi,
     1.5 m above ground, and 2 dB system loss. The **Pocket Node** button
     applies the preset from the worked example.
   - For **Existing Node**, select a project node from the dropdown or choose **Set as Packet Origin** in that node's context menu.
3. Configure **Target Hexel Receiver (RX)**: leave **Use Coverage Test Radio at Target** checked to model your Coverage panel's Test Radio standing in each hexel, or uncheck it to enter custom **RX Sens (dBm)**, **Gain (dBi)**, **Height AGL (m)**, and **Loss (dB)**.
4. Optionally expand **Grid & Link Reliability Settings** to configure:
   - **Hex Grid** (Network-Wide Map and Target Circle) requests a cell radius. Choose **Draft** (`200 m`), **Planning** (`50 m`, default), **Detailed** (`15 m`), or type a **Requested cell radius** equivalent to `10 m`–`500 m` in your display units.
   - **Min Fade Margin (dB)**, **Min Hop Success (%)**, **Max Hop Success (%)**, **Logistic Midpoint (dB)**, and **Steepness**.
5. Click **Run Packet Delivery**.
6. When finished, check **Show probability map overlay** to put the probability
   hexels on the map in place of any visible **Coverage** or **Transmitter Height
   Impact** hex layer. Click **Show RF coverage** in the status bar or close the
   Packet Delivery window to turn off the overlay. Hover over a hexel to see its
   combined delivery chance and top covering repeaters. You can also right-click
   the hexel and open **Details at Point**, then look under **Packet Delivery**.
   The window's **Summary**, **Nodes & Ingress**, and **Covering Repeaters** tabs
   show the full results. **Covering Repeaters** lists each reachable repeater's `Node P`,
   `Hexels` covered, `Mean Contrib` averaged across all evaluated cells, and
   `Max Contrib`.

### Two-Point: Single Point

1. Select **Two-Point: Single Point**.
2. Configure **Packet Origin (TX)** (Map Point or Existing Node).
3. Configure **Target Point (RX)**. **Map Point** accepts coordinates from the map, clipboard, or **Set as Target Point** on empty ground. The same action on a node selects **Existing Node** and uses that node's receiver. For a map point, verify **Use Coverage Test Radio at Target** or customize the RX settings.
4. Keep **Include direct Origin -> Target path** checked to include a single
   radio hop from the origin to the target alongside paths through repeaters.
5. Click **Run Packet Delivery**. Inspect **Summary** for the headline combined chance, repeater-only chance, and direct-path chance, then switch to **Nodes & Ingress** and **Covering Repeaters** for per-node and per-repeater (`Node P`, `TX Margin`, `Hop p`, `Contribution`) breakdowns.

### Two-Point: Target Circle

1. Select **Two-Point: Target Circle** and configure **Packet Origin (TX)** and Target RX radio.
2. Define the **Target Circle (RX Area)**:
   - Click **Draw Circle on Map**, then either **click and drag** from center to edge or **click center then click edge**. Releasing the drag or clicking the edge applies the circle. **Esc** or **Cancel** keeps the previous circle and its result.
   - Or right-click on empty ground and choose **Packet Delivery → Center Target Circle Here**, or type **Center Lat**, **Lon**, and **Radius (m)** (or click **250 m**, **500 m**, **1 km**, **2 km**, **5 km**; or **Paste Center** for `lat, lon` clipboard text).
3. Click **Run Packet Delivery**. When it finishes, inspect **Summary**, **Nodes
   & Ingress**, and **Covering Repeaters** with or without the overlay. The
   repeater rows show `Node P`, `Hexels` covered inside the circle, `Mean Contrib`
   averaged across evaluated circle hexels including `0%` cells, and `Max Contrib`.
4. Read the circle metrics in **Summary**.
   - **Mean Circle RX Chance (all hexels, incl. 0%):** Averages evaluated cells whose centers fall inside the circle. Unreached cells, including cells outside all transmitter ranges, count as `0%`.
   - **Mean RX over reached hexels:** Averages *only* over hexels inside the circle that have `> 0%` probability. Compare it with the reached hexel fraction (`reached / total`) and `Min / Median / Max` to see whether reliability is uniformly modest or split between dead zones and strong pockets.
   - **Bands** group evaluated hexels by probability. Cells flagged **RF estimate unavailable** are excluded from the averages. A cell can be unavailable when the coverage solver lacks terrain or another required RF input.
   - Check the `Grid XX m` readout in **Summary** for the actual cell radius. Large circles and circles at high latitude may use larger cells to stay within 40,000 hexels. A circle smaller than the grid spacing can contain zero cell centers.
5. When the results include map cells, check **Show probability map overlay**.
   The overlay starts off after each run. Hover over a hexel inside the circle
   or open **Details at Point** and look under **Packet Delivery**. In the submenu,
   **RF estimate** reads **Unavailable** for cells the solver could not evaluate.
   **Unreached** marks an evaluated cell with zero delivery chance.
   Click **Show RF coverage** in the status bar to restore the usual RF map.

### Inspect individual routes

In Single Point and Target Circle results, open **Routes**. Select an **Entry
repeater** or an **Exit repeater** to filter the ranked paths. Select a path to
inspect its ordered hops, and enable **Show route on map** to trace it. Single
Point lists the direct hop separately when available. For a circle, each
route's percentage is its mean delivery probability across the evaluated area,
and its last hop on the map points to the cell with the strongest margin.
Individual routes can share links. Use **Summary** for the combined estimate.
The list shows up to 50 relay paths at a time. Entry and exit filters search
for matching paths, including alternatives outside the initial list.

---

## Exporting, overlays, and freshness

- **CSV and JSON exports.** **Copy as CSV** includes node and repeater breakdowns, with `exact_reachability` on node rows. **Copy report JSON** includes the last run's resolved endpoint radios, RF settings, scope and grid settings, warnings, summary metrics, and node estimates. Use `point_exact_reachability` for Single Point and `assumptions.final_delivery_model` to identify how the final probabilities were combined.
- **RF coverage image.** If Packet Delivery is showing and you want an RF
  coverage image, open **File → Export → Coverage Image…** and choose **Show
  RF coverage** before framing the map. This switches the image to RF coverage
  and keeps the Packet Delivery results available for CSV or JSON copy. See
  [export a coverage image](generate-and-export-coverage.md#export-a-coverage-image-pngjpeg).
- **Clear test points** clears the endpoints, cancels active work, and removes the previous result and its map overlay. The scope and radio settings stay selected.
- **Overlay interaction:** Checking **Show probability map overlay** displays Packet Delivery hexels in place of the regular **Coverage** layer and automatically hides **Transmitter Height Impact** (uncheck it to restore the regular **Coverage** map). Only one analysis overlay colors the map at a time.
- **Refreshing results.** After you change inputs used by the last run, the
  orange banner marks the displayed report as stale. RidgeCast hides the
  previous route and probability map. Run Packet Delivery again to refresh
  the map and report.

---

## Assumptions and limitations

- **Static link independence.** The model treats distinct directed links as independent, given the selected RF inputs. All scopes account for shared links among routes.
- **Receiver reference.** Packet Delivery uses the modeled effective noise floor for point and area links. Area runs use the CPU vertex grid to evaluate receiver noise at each location.
- **Input availability.** Some point propagation models can use fallback elevations where terrain tiles are missing. Area estimates depend on the coverage solver's sampled grid, terrain, and available noise data.
- **Physical reception model.** These probabilities describe one transmission per link. Firmware hop limits, collisions, airtime limits, repeater duty cycles, and retries fall outside the model.
- **Coverage Range clipping:** In **Network-Wide Map** and **Target Circle**, each repeater is evaluated only within its configured **Coverage Range**; hexels outside every repeater's range appear as `0%` unreached inside a Target Circle (or uncolored in Network-Wide Map). **Two-Point: Single Point** evaluates full point-to-point RF profiles without Coverage Range clipping.
- **High latitudes.** The area coverage sampler can under-sample the east and west edges of a repeater's range at high latitudes. Use Single Point when a specific location near those edges matters.

---

## Traffic Simulation

> **Experimental.** Switch to **Experimental** mode to use this. Verify its results before acting on them.

Use **Analysis → Traffic Simulation**, or choose
**Traffic Simulation** in Packet Delivery. To start with a specific radio,
right-click it on the map and choose **Simulate Traffic from Here**.
The study sits beside the 2D map or underneath it on narrower screens.
**Traffic focus** is off by default, so the map uses your usual link and label
settings. Turn it on in the map toolbar to hide ordinary link lines and keep
labels for endpoints, selected sites and the current event. Hover another
site to identify it. Turning off **Traffic focus** or closing the study
restores your usual map display.

### Send a burst across your network

1. In **Setup**, choose **From** (A) and **To** (B) by name or choose **Map**
   beside a field and click a radio. Escape cancels picking. Use **Swap** to
   test the other direction. Under **Multiple senders**, you can schedule
   the same series from several radios to one recipient.
2. Choose **One message**, **Burst of 3** (100 ms apart) or **Check-ins**
   (one second apart). Primary senders start together by default. Under **Message and timing
   settings**, adjust payload, spacing and the deadline for each message.
   Choose **Direct message (DM)** to track replies. For MeshCore DMs, use
   **Set a MeshCore relay path** to enter the relay sequence. The retry policy is
   under **Message and timing settings**. **Add a group
   flood stream** schedules a second sender and recipient with an independent
   start time. It uses the same message count, spacing and payload. **Advanced
   timing and limits** controls observation time, extra listening time (drain),
   seed, sender start jitter and work limits.
3. Choose a default firmware model. MeshCore maps project users to Companions and
   repeaters to Simple repeaters. Meshtastic maps them to Clients and Routers
   with rebroadcast All. Users and repeaters can both send and receive
   scheduled traffic while keeping their forwarding roles.
4. Use **Radio assumptions** to set individual firmware, role and application
   channel. Group controls apply roles to radios whose firmware supports that
   role. An explicit compatible role takes precedence over the project mapping.
   A MeshCore repeater selected to receive group traffic listens
   on its study application channel and still forwards unscoped floods.
   These settings apply only to the study.
5. Choose **Watch live** to see one run on the open network, or set **Trials**
   beside the run controls and choose **Run trials** to compare results across
   seeds. The **Traffic** section shows whether senders use fixed start times or jitter.
   The worker prepares terrain paths once per network version. **Stop** cancels
   the active operation.
   A stopped or incomplete run leaves the previous completed result available.

### What the network supplies

The study includes 2–64 enabled radios from projects with up to 4,096
entries. Hidden radios still participate. Markers and disabled radios stay
out. The project supplies positions, effective transmit power, antennas,
fixed carriers, terrain and propagation settings. Change these in the usual
network and system editors. No prior link calculation is needed. The worker
uses locally cached terrain and land cover. If the report shows missing
paths and your cache lacks terrain, open **Layers → Data preparation →
Prepare Offline Area** in the Advanced Layers Drawer. Cover the area between
the radios and run the study again. [Prepare an area for offline work](work-offline-and-manage-caches.md#prepare-an-area-for-offline-work)
explains how to check what's available. The worker evaluates
both directions between every pair, because even signals too weak to form a
viable link can add interference.

This experiment uses an SF7 modem, 125 kHz bandwidth and coding rate 4/5.
Review any difference from your requested modem in **Radio assumptions**.
Set a fixed carrier for a radio configured to follow its peer. Radios on
different application channels may still interfere. See the
[model limits](../reference/model-limitations.md) before interpreting a trial.

### Inspect a delivery

**Results** shows how many eligible deliveries arrived on time. Unknown
outcomes and deadlines still open when observation ends are excluded.
An explicit reply is separate from delivery. Select a message to see its
outcome and any recorded radio activity. In a larger run, search by name
or message number and filter by outcome or sender.

When the recorded events are sufficient, **Delivery path** lists the sender,
the relays that forwarded the delivered copy, and the recipient. The map draws
that path at the delivery event. **Radio event** identifies the individual
transmitter and receiver for the currently selected hop.

Choose **Play events** to watch the selected message at a readable pace.
Playback emphasizes recorded transmissions, decodes, deliveries and replies.
The timestamp shows the simulated time. Use **Pause** to hold a frame.
Expand **Show radio events** to scrub or step through every retained event,
including events at the same time. The map outlines the radio that acted.
Blue connects a recorded sender and receiver. Orange marks any other
recorded signals overlapping at that receiver. A partial log
can omit events or interferers without changing delivery counts. Use
**Collect events for this message** on a local run to repeat the trial with
the same paths and concentrate the limited event log on that message.
**Study settings** includes delay statistics and radio activity.

### Watch traffic and inspect collisions

**Watch live** shows transmitting radios in blue, then draws reception hops
as they complete. At a collision, blue shows the wanted signal and orange
shows the strongest overlapping signal. Use **Pause**, **Step** or a speed
control to inspect a busy period. Click a recent event to pause and hold its
highlight on the map. **Resume** returns to live activity.

**Run trials** uses consecutive seeds with detailed traces disabled. Enable
sender start jitter to vary the load timing across trials. With zero jitter,
the send schedule is fixed and seeds vary modeled access and protocol choices.
The results report collision losses per eligible reception, a range across
assessable trials, and counts by receiver. Select a receiver with collisions
and choose **Inspect collisions** on an affected seed. This reruns that seed
and opens the collision events at that receiver. The detail shows the radio
hop that collided and whether the original message still made its deadline.
Choose **Load full message replay** to follow that message from its source.
**Back to trials** restores the selected comparison version and receiver.
Choose **Watch this seed** to see all traffic with that seed's frozen settings.
For saved network alternatives, **Replay this seed** opens the detailed result.
[How RidgeCast counts collisions](../reference/packet-simulation.md#modeled-collision-loss)

### Compare a change

Choose **Compare a change** to keep the displayed run as a baseline.
For a study-only change, open **Radio assumptions** and change one relay's
application channel. Keep the same endpoints and see whether messages
still arrive on time when that relay is on a different application channel.
The carrier stays the same, so its signals can still interfere. You can
also edit the network or select a saved alternative under
**Network version**. The alternative is evaluated without applying it to
your project. **Run comparison** gives each pair identical traffic, observation
windows and seeds. Results show changes such as a relay's firmware, role or
channel alongside collision rates for matched seeds with reception evidence.
They also list the receivers with the largest rate changes.
Restore mismatched settings
individually or **Unpin baseline** to try different traffic. Select **Baseline**
or **Variant** to inspect that run. Map highlights pause when the recorded
network no longer matches, or when inspecting a saved alternative.

### Save and revisit a study

The **Study** menu offers **Rerun saved inputs** to repeat the original
local study without replacing your draft edits. **Export study** saves a
JSON report with radio aliases, settings, profile versions, trial summaries
and any recorded events. Project names, coordinates and application channel
IDs stay local.
**Open historical study** reads a report without executing it. Older files
can have fewer details. Historical reports are unverified and read-only,
with no live map or rerun. Choose **Back to current study** to return.
**Study → Packet Delivery analysis** returns to one-way probability analysis.

## Related guides

- [Analyze network resilience](analyze-network-resilience.md) — snapshot graph health, independent routes, and N-1 failure sweeps
- [Use companion guides](use-companion-guides.md) — in-app **Guide** buttons, including the Packet Delivery Guide
- [Network-analysis commands](../reference/network-analysis.md) — full command, prerequisite, and assumptions reference
- [Network analysis concepts](../concepts/network-analysis.md) — how snapshots, link margins, and modeled probabilities relate
