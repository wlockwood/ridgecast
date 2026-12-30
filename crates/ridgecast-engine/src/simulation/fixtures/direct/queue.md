# Direct queue and contention fixtures

These shared ruleset 2 conventions extend the [MeshCore](meshcore.md) and [Meshtastic](meshtastic.md) synthetic traces. They describe the simulator's bounded queue and independent random draws. They do not qualify hardware behavior.

| Local event | Simulator policy | Regression |
| --- | --- | --- |
| A reliable wait expires with the same copy still in the queue or a retry due and no room to send it | Keep the attempt pending and schedule another wait of the same base duration. No new transmission or retry credit is consumed. A subsequent ACK can still cancel this wait. | Twenty zero-hop MeshCore messages outlast the first 1,086 ms wait. Thirty maximum-size Meshtastic frames also outlast a wait. On one-way paths every admitted message ends with a timeout after two or three emissions respectively. |
| A transmitted copy reaches its final timeout | Record the timeout on schedule even when unrelated traffic fills every queue slot. | The no-retry MeshCore send expires at 1,086,000 µs. The third Meshtastic attempt expires at 79,100,000 µs after accounting for 64 local sends. |
| Eight accepted MeshCore direct messages and 56 groups fill the queue | A refused ninth direct send leaves local ACK expectations, outgoing packet history and contact state unchanged. Incoming packet history still records accepted decodes. | A synthetic long return chain keeps the first ACK out of the sender's transmit burst. The late decode confirms the first send while retaining its earlier timeout. |
| A CLIENT hears a relayed data duplicate while waiting to ACK | Cancel only a queued copy of the same sender, recipient, message, body and attempt. | Node 6 hears the duplicate at 215,202 µs, sends its waiting broadcast, then transmits the first ACK before 500,000 µs. |
| Queue admission begins a new CAD sequence | Keep the logical ID and local CAD retry count. Use a draw index with the body in the low byte, the origin attempt in the next byte, then route family and flood or preferred-hop state. Index zero remains the original flood stream. | Replaying busy intervals produces identical backoff sequences for the same input and independent draws for data, ACK and retry. |

See [the direct cases](../../protocol/direct_tests.rs) and [access tests](../../access.rs).
