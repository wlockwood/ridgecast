# How site portfolios are compared

A site portfolio is a set of masts that can reach the current network.
RidgeCast samples 2,000 to 15,000 weighted demands inside a polygon, including
any priority points. A point uses the signal in its containing hex. The
automatic scan takes the highest observed Site Finder probe per hex, then
suppresses nearby peaks. It targets 100 to 500 choices before limits on
usable land. You can also supply a smaller inventory.

RidgeCast prepares the full CPU radial coverage grid once per configuration.
It stores sparse margins in tenths of a decibel and separate bit masks for
service and service at least 10 dB above threshold. The threshold test uses
the original margin. The mountain-wall screen removes unlikely backbone
links before both directional link budgets are calculated. Each enabled
existing radio can serve as a backbone entry. All additions must reach one
within the hop limit. Costs include relay sites.

The search compares several priorities. It prices each new site together
with the additional relays along a least-cost path. A lazy priority queue
avoids rescoring choices whose maximum gain cannot win. A short search
swaps one or two sites or changes a mast configuration, remembering recent
choices to limit cycles. Budget, spacing and connectivity apply to the
whole bundle. Only one configuration can be chosen per site.

Final comparisons use the full CPU masks and link budgets retained during
preparation. The search removes each new site in turn and drops downstream
sites cut off from the backbone. The largest lost demand is the **N-1 loss**.
Backup counts overlapping service. A common relay can still take down two
overlapping transmitters. An articulation point splits the graph when lost.

Up to five distinct choices show useful tradeoffs among gain, resilience,
cost, hops and redundant coverage. A small or tightly constrained network
may offer fewer. The heuristic can miss a better combination. Check the
[limitations](../reference/model-limitations.md) before
[applying a portfolio](../how-to/optimize-network-sites.md).
