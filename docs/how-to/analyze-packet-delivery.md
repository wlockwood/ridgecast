# Estimate end-to-end packet delivery probability

Packet Delivery analysis estimates the **one-way** probability that a packet transmitted from any location on the map (or from an existing node) is successfully received across your repeater network, at a single target coordinate or node, or inside a target circle drawn on the map.

In the overlays and statistics below, a **hexel** means one cell of RidgeCast's global hexagonal coverage grid.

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
- **No pre-computed Coverage run required:** **Network-Wide Map** and **Target Circle** run their own background coverage evaluation using your configured **Coverage Range** (`Coverage` panel and per-node range overrides). **Two-Point: Single Point**, by contrast, evaluates point-to-point directional RF links to the target directly without clipping repeaters by **Coverage Range**.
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

For **Network-Wide Map** and **Target Circle**, RidgeCast combines covering
repeaters independently at each hexel `h`:

```text
P_hex(h) = 1 - product_r (1 - P_node(r) * p_{r -> h})
```

Here, `p_{r -> h}` is the final-hop probability from repeater `r` to your
configured **Target Receiver** at `h`. The map approximation can be optimistic
when covering repeaters depend on the same upstream link. A simulated estimate in a
node row applies to that node only.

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
   - The map estimate combines `0.80 * 0.50 = 40.0%` from `R1` and `0.5608 * 0.50 = 28.04%` from `R4` as independent contributions, giving **56.8%**.
   - Single Point first requires the shared 80% ingress to `R1`. Given that ingress, the receiver can be reached by `R1` at 50% or by `R4` at `0.701 * 0.50`. That gives `0.80 * (1 - (1 - 0.50) * (1 - 0.701 * 0.50))`, or **54.0%**.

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
   - **Hex Grid** (Network-Wide Map and Target Circle) requests a cell radius. Choose **Draft** (`200 m`), **Planning** (`50 m`, default), **Detailed** (`15 m`), or set **Hex (m)** from `10 m` to `500 m`.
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

- **Static link independence.** The model treats distinct directed links as independent, given the selected RF inputs. Single Point accounts for shared links among complete routes. The hexel estimate assumes independent reception at the covering repeaters.
- **Receiver reference.** Packet Delivery uses the modeled effective noise floor for point and area links. Area runs use the CPU vertex grid to evaluate receiver noise at each location.
- **Input availability.** Some point propagation models can use fallback elevations where terrain tiles are missing. Area estimates depend on the coverage solver's sampled grid, terrain, and available noise data.
- **Physical reception model.** These probabilities describe one transmission per link. Firmware hop limits, collisions, airtime limits, repeater duty cycles, and retries fall outside the model.
- **Coverage Range clipping:** In **Network-Wide Map** and **Target Circle**, each repeater is evaluated only within its configured **Coverage Range**; hexels outside every repeater's range appear as `0%` unreached inside a Target Circle (or uncolored in Network-Wide Map). **Two-Point: Single Point** evaluates full point-to-point RF profiles without Coverage Range clipping.
- **High latitudes.** The area coverage sampler can under-sample the east and west edges of a repeater's range at high latitudes. Use Single Point when a specific location near those edges matters.

---

## Related guides

- [Analyze network resilience](analyze-network-resilience.md) — snapshot graph health, independent routes, and N-1 failure sweeps
- [Use companion guides](use-companion-guides.md) — in-app **Guide** buttons, including the Packet Delivery Guide
- [Network-analysis commands](../reference/network-analysis.md) — full command, prerequisite, and assumptions reference
- [Network analysis concepts](../concepts/network-analysis.md) — how snapshots, link margins, and modeled probabilities relate
