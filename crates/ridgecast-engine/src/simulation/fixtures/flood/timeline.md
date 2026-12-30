# Hand-worked quiet and burst timelines

Shared acceptance fixture for the independent [MeshCore](meshcore.md) and [Meshtastic](meshtastic.md) models. Use synthetic radio v1, seed 3, trial 0 and the addressed protocol stream 4. Each path is 300 m with 1 µs delay. Powers are −100 dBm on 1→2, 2→3, 4→2, 4→3 and 4→5, otherwise −140 dBm. Residual background is −120 dBm. All application channels are 1.

All initial frames and first forwards occupy 56,576 µs. Eligibility starts a 1,024 µs CAD. The synthetic access profile uses a −112 dBm threshold, no misses, up to eight deferrals of one to four 1 ms slots, 500 µs turnaround and 64 queue slots. Application deadlines do not expire radio work. The radio cannot receive during sensing, transmission or turnaround.

| Run | Actor | Event | Expected time in µs |
| --- | --- | --- | --- |
| Both | 1 | Create group 7, sense then transmit | 0, [1,024, 57,600) |
| Quiet | 2 | Decode 7, delay 72 ms, sense then forward | 57,601, [130,625, 187,201) |
| Quiet | 3 | Deliver 7 | 187,202 |
| Burst | 4 | Create broadcast 8, draw zero slots, sense then transmit | 0, [1,024, 57,600) |
| Burst | 2 | Equal arrivals compete, neither locks | [1,025, 57,601) |
| Burst | 3 | Physical decode of 8, family rejection | 57,601 |
| Burst | 5 | Deliver 8, draw three slots, sense then forward | 57,601, [88,625, 145,201) |

The group repeater's quiet busy time is 2 × 56,576 = 113,152 µs. In the burst it has no forward. Reverse input order for the same result. In a separate broadcast-only variant add node 6, with strong 4→6, 5→6 and 6→5. The forwarded duplicate arrives at 145,202 µs. A CLIENT cancels its 63-slot forward. Changing only that role to ROUTER retains its 15-slot send at [208,625, 265,201).
