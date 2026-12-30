# Traffic Simulation evidence and scorecard

**Experimental.** Use [Traffic Simulation](../how-to/analyze-packet-delivery.md#traffic-simulation)
to investigate how traffic might change the outcome of a plan. For example,
a relay can hear a check-in when the channel is quiet and miss the same
check-in when a second sender starts. The trace explains that model decision.
It cannot establish why a real radio missed a frame.

The desktop study takes radio positions, transmit powers, antenna settings
and fixed carriers from the open network. It evaluates terrain paths in each
direction before applying the experimental receiver and protocol models.
The engineering checks below use controlled inputs. The
[MCP simulation API](mcp-server.md#traffic-simulation) continues to use
explicit synthetic radio paths.

Repeaters can be sources and recipients for the scheduled packet classes.
The simulator uses the selected firmware family's wire format and timing
while keeping each radio's forwarding role. In MeshCore, this includes
study channel membership for repeaters selected as group recipients and
the modeled direct reply exchange. Firmware-specific application behavior
such as [MeshCore repeater management commands](https://github.com/meshcore-dev/MeshCore/blob/81dbae592ffad40b4212bc0b37e82b38da08f4bc/examples/simple_repeater/MyMesh.cpp#L602-L689)
is outside these study models.

## Modeled collision loss

The receiver records a collision when the desired signal would clear the
current phase threshold against residual noise and simultaneous transmissions
make it fail. The event records the affected receiver, frame, phase and time
interval, plus the strongest coupled contributor by the lower bound of its
received power. The frame and parent event IDs identify the transmission in a
detailed trace. Overlap can also result in successful capture of the stronger
signal. A receiver already locked to a different frame is reported as busy.

The rate is collision losses divided by eligible receptions. Count each frame
once per receiver when it arrives while that radio is listening, uses a
compatible modem, is detectable, starts within observation and fits through
the drain. Successful decodes and resolved failures at these receivers enter
the denominator. Weak, incompatible and deaf receptions and frames cut short
by the study window have their own counts. Where the simulation encounters
unknown RF evidence, the whole-run rate is unavailable. Trace settings and
display limits do not affect these counts.

Each trial samples the configured model and workload. The range across
measured trial rates describes variation across those seeds and settings.

## Evidence by profile

| Profile | Source behavior | Receiver evidence | Field prediction |
| --- | --- | --- | --- |
| MeshCore 1.18.0, revision `81dbae59` | [Group flood](../../crates/ridgecast-engine/src/simulation/fixtures/profiles/meshcore.md) and [direct](../../crates/ridgecast-engine/src/simulation/fixtures/direct/meshcore.md) fixtures for Companion and Simple Repeater | Synthetic SF7 threshold v1 | Unevaluated |
| Meshtastic 2.7.16, revision `a5972303` | [Broadcast](../../crates/ridgecast-engine/src/simulation/fixtures/profiles/meshtastic.md) and [direct](../../crates/ridgecast-engine/src/simulation/fixtures/direct/meshtastic.md) fixtures for Client and Router with rebroadcast All | Synthetic SF7 threshold v1 | Unevaluated |

The weakest relevant evidence governs the result. Source checks compare
independent Rust decisions to hand-reviewed vectors for the listed roles,
settings and exception paths. The linked matrices give full revisions and
omissions. No node firmware was run. A failed profile check blocks release
for that revision. Maintainers mark it regressed in the run registry so new
runs refuse it while the original manifests and historical results remain
readable. No other revision inherits these checks.

## Scorecard

The [comparison protocol](../../crates/ridgecast-engine/src/simulation/fixtures/validation/protocol.md)
defines the controls and thresholds. These engineering checks use synthetic
inputs. They give no estimate of accuracy at your sites.

| Check | Outcome |
| --- | --- |
| Quiet reachability | With independent paths, a 20% direct chance plus three 90% hops gives 78.32%. A two-transmission cutoff leaves 20%. Neither control models channel use. |
| Fixed radio schedule, no forwarding | Simultaneous equal signals at −100 dBm gave zero decodes. At −90 and −110 dBm only the stronger frame decoded. At a separation of 56,576 µs both decoded. A stronger interferer arriving 30,000 µs into the first frame spoiled it without taking over. |
| Free-running group flood, seed 3 | In quiet the repeater transmitted for 56,576 µs and the message arrived at 187,202 µs. With a hidden sender the repeater never forwarded. The intended recipient missed the message while the other sender's recipient succeeded. |
| Busy relay and queue pressure | An 80-message burst filled the source queue. The relay was busy for 1,947,975 µs out of two seconds. One message arrived on time, one arrived late and 78 never arrived during the study. |
| Weak return path | One timely delivery, one retry and no sender confirmation. With a usable return path the sender received confirmation. |
| Changed propagation | Blocking the last hop changed a delivery to a miss with identical traffic. In a separate engine check all three messages arrived on time over flat synthetic terrain. With a central ridge none did. |
| Withheld synthetic site and day | **Disagreement.** Of three scheduled messages, two had enough listening evidence. The model predicted both on time. One arrived on time and one missed, an absolute rate error of 50 percentage points. The single joint arrival differed by 42,399 µs. The third outcome is unknown. Overall on-time delivery could range from one to two of three. |
| Field delivery and collision curves | Unavailable. Zero independent permitted recordings with matched send and monitoring evidence. No field Brier score, calibration, latency error, collision labels or uncertainty interval. |
| Matched external comparison | Unavailable for Meshtasticator and HopReach. No versioned offline outputs matched the scenarios, roles, geography, channels, schedules and observation windows. |
| Blind deployment ranking | Unavailable. No pair of independent observed deployment outcomes. No superiority claim. |

## Matched quiet and loaded controls

The seed 3 experiment uses the same five radios and roles throughout.
At time zero MeshCore companion 1 sends to companion 3 through repeater 2.
Under load, Meshtastic client 4 also sends to router 5 at time zero.
Senders 1 and 4 cannot hear one another. Both reach repeater 2 at −100 dBm.
The other strong directions are 2 to 3 and 4 to 5. All remaining paths are
−140 dBm. Each sender has one second to reach its recipient.

| Schedule and recipient | Packet Delivery reachability | At most two transmissions | Event outcome |
| --- | --- | --- | --- |
| Quiet, 1 to 3 | 100% via 2 | Reachable | On time |
| Loaded, 1 to 3 | 100% via 2 | Reachable | Missed |
| Loaded, 4 to 5 | 100% directly | Reachable | On time |
| Quiet, 1 to 3 with 2 to 3 blocked | 0% | Unreachable | Missed |

The two topology checks use each scheduled message's endpoints. They treat
compatible −100 dBm paths as reliable in isolation and −140 dBm paths as
unusable. Neither accounts for simultaneous transmissions or deadlines.
The event run includes interference from 4 at 2 even though 2 cannot decode
Meshtastic messages. Both arrivals lose lock acquisition and 2 never forwards.
These deterministic checks use one seed with no random fading. There is no
sampling interval or evidence of field accuracy.

## Why a recording may be insufficient

A receive log shows only what was heard. Missing entries can reflect silence,
incomplete monitoring or logging gaps. Count a miss only with a known send,
an intended listener and continuous monitoring on the right channel covering
the entire matching interval. A receipt alone cannot identify preamble lock
or interference. A single deterministic trial supplies no calibrated probability.

The engine check uses a [synthetic recording](../../crates/ridgecast-engine/src/simulation/fixtures/validation/group.csv)
with one predeclared receiver. It freezes station matches and holds out both a
peer site and a later UTC day. One earlier send and its reception stay outside
evaluation. No parameters were fitted. The third evaluated send lacks a full
two-second monitoring window. The resulting range accounts for that unknown
outcome only.

This check is limited to synthetic MeshCore ruleset 1 companion group
messages with a known application schedule and one radio attempt each.
The recording owner must supply rights, exact clock origin and zero clock
error, firmware, receiver model, scenario and directional propagation identities.
The replay rejects contradictory timing, including a receipt before its send,
a receipt more than two seconds after it or a second receipt for the same
single attempt.
The simulation runs the application schedule independently. Feeding recorded
forwards into that run could cause the same frame to be forwarded twice.
Ordinary reports and receive-only imports do not produce measured delivery
rates. For recording requirements see [Compare field logs](../how-to/compare-field-logs.md)
and [Test on withheld observations](../how-to/validate-field-observations.md).

Use a recording whose eligible delivery outcomes and received-power errors
have never been inspected. Once a field comparison is accepted, RidgeCast
remembers whether it revealed delivery outcomes, even if the recording had
no signal-strength readings. Comparing that same recording again cannot
produce a fresh replay score in the same process. Canceling or discarding a
comparison before acceptance preserves freshness. Diagnostics with no
eligible outcome preserve it too. RidgeCast tracks a fingerprint of the
recording bytes in memory. Keep your own record of earlier sessions and
manual inspection, including any reformatted or overlapping files.
