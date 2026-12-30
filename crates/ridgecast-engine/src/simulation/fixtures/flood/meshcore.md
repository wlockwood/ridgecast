# MeshCore group flood checks

Ruleset 1 replays the unchanged [source matrix](../profiles/meshcore.md) and [ordered actions](../profiles/meshcore.json). In this independent model the opaque message ID supplies the eight hash bytes. The low byte of the synthetic repeater ID supplies the path hash on a run. The replay injects its explicit hash and estimate.

A full 160-slot initial cache retains hash 1 through elapsed time and a matching receive. Inserting 161 evicts 1, then inserting 1 evicts 2. There is no time expiry. A one-byte path with four local matches is ambiguous and fails the loop check independently of physical losses. The forwarder tests also exercise disabled and denied wildcard decisions. The selectable profile remains the unscoped, enabled repeater in the matrix.

For eight application bytes the origin and first forward are 21 and 22 bytes. Both have seven coding blocks at SF7 for 56,576 µs. A second forward at 23 bytes needs eight blocks for 61,696 µs, so the whole-millisecond half-airtime factor is 30 and the largest modeled delay is 150 ms.
