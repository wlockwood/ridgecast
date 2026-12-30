# Radio checks and LoRa packet timing

> **Experimental.** Radio checks are available in Experimental mode. Advanced
> mode shows only each node's EIRP and ERP readout.

**Advisory — verify with your regulator.** This is a planning screen.
It cannot determine whether you may transmit. Verify equipment authorization,
license, application, station class, occupied bandwidth, channel access,
emissions, antenna, RF exposure and local conditions separately.

## Check a site or the whole network

In Experimental mode, in the node editor, choose **None**, **US** or **EU** beside the power readout.
For the US, choose the service too. This session setting applies across editors
and reports. It starts at **None**. Changing the screen leaves the network alone.

In Experimental mode, open **Analysis → Analysis Results → Regional radio checks (experimental)**.
Choose the screen and click **Run Radio Checks**, or use **Analysis → Network
Health → Radio Checks (experimental)**. The table covers the active radio analysis set.
It records its own frequency, region and rule. Rerun after changes.
You can copy the table as CSV or include it in the JSON report.

- **EIRP** is transmitter output in dBm plus peak antenna gain in dBi minus
  system loss in dB. The node's local overrides take priority over its system.
  **ERP** references a half-wave dipole, about 2.15 dB below EIRP.
  This uses rated peak gain even if a particular link is off axis.
- **Hops** requires current calculated links and a single selected destination.
  The count is the fewest directed transmissions to that site through links
  meeting the analysis policy. The destination itself takes zero. A warning
  means even the shortest path exceeds that source's configured hop limit.
  This check ignores protocol compatibility and does not constrain Best Route.
- **Duty** estimates time transmitting for each radio. **Busiest carrier utilization**
  reports the largest sum at any one configured center frequency. Radios using
  different access tones still share airtime. Each CSV row gives its own
  center frequency and the load for that carrier. These estimates use the
  configured frequency even when a radio can follow a peer.
  Missing LoRa profiles are excluded and counted. Values above 100% indicate
  excess demand. Traffic is an input, including relays and retries. There is
  no automatic flood, interference, spatial reuse or collision simulation.

## Estimate latency from packet airtime

In the systems manager enable **LoRa packet timing**. Start with
[Meshtastic Long Fast](https://meshtastic.org/docs/overview/radio-settings/)
(SF11, 250 kHz, 4/5, [16 preamble symbols](https://github.com/meshtastic/firmware/blob/develop/src/mesh/RadioInterface.h))
or [MeshCore narrow](https://github.com/meshcore-dev/MeshCore/blob/main/docs/cli_commands.md)
(SF8, 62.5 kHz, 4/5, [32 preamble symbols](https://github.com/meshcore-dev/MeshCore/blob/main/src/helpers/radiolib/RadioLibWrappers.h)).
Verify actual settings on your firmware. Presets only change those four fields.

Set total radio payload bytes including protocol overhead, transmissions per
hour **per radio**, hop limit including the first transmission, and additional
waiting or processing time. The initial 32 bytes, 12 transmissions per hour,
three hops and zero extra delay are examples. If your protocol counts only
relays, add one for the first transmission. Adjust receiver noise bandwidth
and sensitivity separately. Timing leaves RF predictions and the throughput
model's assumed data rate alone.

**Best Route → Lowest latency** uses a directed delay if present, then the
explicit uniform analysis delay, then the transmitting system's airtime plus
extra delay. Explicit zero counts as known. Hops without timing are unavailable
to this objective. Waiting adds latency and consumes no airtime.

The [Semtech SX1276 formula, §4.1.1.7](https://cdn.sparkfun.com/assets/7/7/3/2/2/SX1276_Datasheet.pdf#page=31)
uses symbol duration T = 2^SF / bandwidth in Hz. RidgeCast assumes an explicit
header, payload CRC and low data rate optimization D = 1 when T exceeds 16 ms,
otherwise 0. For payload B bytes and coding rate 4/C,

```text
payload symbols = 8 + C × max(0, ceil((8B − 4SF + 44) / (4 × (SF − 2D))))
airtime seconds = (preamble + 4.25 + payload symbols) × T
duty percent = 100 × airtime seconds × transmissions per hour / 3600
```

For 20 bytes, 125 kHz, 4/5 and eight preamble symbols, SF7 takes 56.576 ms
and SF12 takes 1,318.912 ms. Tests cover all six spreading factors in the
[published comparison](https://doi.org/10.1049/iet-com.2019.0168).

## EU short-range device assumptions

The screen uses these non-specific SRD alternatives from
[Commission Implementing Decision (EU) 2025/105](https://eur-lex.europa.eu/eli/dec_impl/2025/105/oj/eng).
Check national implementation and the applicable ETSI standard.
Antenna power is ERP. The check uses the configured LoRa width around the
radio frequency (the project default unless overridden), or only the center when width is unknown. A channel that
crosses a row boundary needs individual review.

| MHz | Maximum ERP | Duty-cycle alternative | Entry |
| --- | ---: | ---: | --- |
| 863–865 | 25 mW | 0.1% | 46a |
| 865–868 | 25 mW | 1% | 47 |
| 868–868.6 | 25 mW | 1% | 48 |
| 868.7–869.2 | 25 mW | 0.1% | 50 |
| 869.4–869.65 | 500 mW | 10% | 54 |
| 869.7–870 | 5 mW | No duty check for this option | 56a |
| 869.7–870 | 25 mW | 1% | 56b |

Duty compares estimated average transmissions with the selected alternative.
It cannot certify compliance in every observation interval. Other access
techniques, reserved applications and higher-power special cases are outside
this table. Missing traffic leaves duty unknown.

## US assumptions

| Selected service | What the screen compares |
| --- | --- |
| [FCC Part 15.247](https://www.law.cornell.edu/cfr/text/47/15.247) at 902–928 MHz | 1 W conducted for digital modulation or at least 50 hopping channels, 0.25 W for 25–49 eligible hops. Reduce conducted power by gain over 6 dBi, conservatively ignoring cable loss for this adjustment. Verify measured 6 dB bandwidth of at least 500 kHz for digital modulation. Narrow LoRa triggers review. For hopping check actual channel count, separation, bandwidth and dwell time. |
| [FRS channels](https://www.law.cornell.edu/cfr/text/47/95.563) and [power](https://www.law.cornell.edu/cfr/text/47/95.567) | 0.5 W ERP on 8–14 and 2 W ERP on 1–7 and 15–22. |
| [GMRS channels](https://www.law.cornell.edu/cfr/text/47/95.1763) and [power](https://www.law.cornell.edu/cfr/text/47/95.1767) | Main channels use transmitter output, 50 W for mobile and 15 W for fixed stations. The mobile/portable option screens 462 MHz interstitial channels at 5 W ERP and 467 MHz interstitial channels at 0.5 W ERP for handhelds only. The fixed option covers main channels only. Check repeater input restrictions. |
| [Part 97](https://www.law.cornell.edu/cfr/text/47/97.313) | Information only. Use the minimum necessary transmitter power. Verify privileges and applicable peak envelope power restrictions. |

FRS and GMRS matching requires a listed center within 1 Hz. The screen cannot
confirm whether a device, modulation or transmission purpose is authorized.
