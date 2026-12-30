# Co-channel interference scenarios

> **Experimental.** Switch to **Experimental** mode to use this. Verify its results before acting on them.

## Desktop

In **Experimental** mode, open a [Link Profile](../how-to/evaluate-a-radio-link.md)
and select **Interference**. Refresh the profile first if it shows a prior
result. The study uses the accepted link settings and leaves the network,
measurements and radios unchanged.

1. Select **A → B** to study reception at B or **B → A** for reception at A.
   The frequency starts at the link channel. A fixed-frequency radio must
   match the requested channel.
2. Choose how to account for background noise. If the receiver measurement
   already contains these transmissions, choose **Floor already includes
   these sources** to avoid counting the same power twice. Choose **Floor
   excludes these sources** only when they were absent. **Model without
   shared traffic** ignores measurements and the occupancy estimate.
3. Use **Add transmitter** for up to 64 distinct network radios other than
   the endpoints. Set each overlap between 0 and 1. For example, 0.5 admits
   half the received power throughout this static study. It does not mean
   the transmitter is active half the time.
4. Select **Run scenario**. Compare the original signal-to-noise ratio
   (SNR) with the signal-to-interference-plus-noise ratio (SINR). Check
   each source's admitted power and the model and data revisions below.
   A missing reverse noise reference can leave the two-way report
   unavailable while the selected direction remains valid.

**Cancel** or edit a study input to stop pending work. **Last completed**
shows the inputs of the retained calculation. Run again after changes to
compare the new settings. The scenario is temporary.

## MCP

Use the Model Context Protocol (**MCP**, `ridgecast-mcp`) tool `start_interference_scenario` to evaluate a desired link with up to 64 named co-channel transmitters. This MCP tool works independently of the desktop interface mode. The job captures the selected CPU propagation model, receiver configuration, feed losses, and horizontal/elevation antenna gains before starting. Poll `job_status` and cancel with `cancel_job`. The standard `evaluate_link` response and default coverage and analysis results still report SNR.

For aggregate noise assumptions in the desktop application, switch to
**Advanced** and open **Settings → Ambient Noise Settings**.

Example request:

```json
{
  "session_id": "SESSION",
  "from": {"node": "Desired site"},
  "to": {"node": "Receiver"},
  "frequency_mhz": 915,
  "background_policy": "modeled_without_occupancy",
  "interferers": [
    {"node": "Neighbor site", "overlap_fraction": 0.5}
  ]
}
```

If you omit `frequency_mhz`, the scenario uses the required network session's
frequency. Each resolved network node may appear once in `interferers`, even
if several names resolve to it. See [MCP endpoint parameters](mcp-server.md).

Each interferer supplies a simultaneous overlap fraction from 0 to 1. This
scenario assumption multiplies received linear power. A zero fraction
contributes zero power and requires no propagation work. Positive-overlap
paths with missing terrain produce unknown contributions and an unavailable
aggregate SINR when the background excludes those sources.

Choose one explicit background policy:

| Value | Meaning |
| --- | --- |
| `modeled_without_occupancy` | Recalculate the receiver/incidental man-made background with the aggregate shared-band occupancy prior disabled and measurements excluded, then add named sources. |
| `selected_floor_excludes_interferers` | Use the normally selected floor and add named sources. You attest that the selected measurement or modeled floor excludes them. |
| `selected_floor_includes_interferers` | Use a selected floor that already contains these sources. Report their individual powers without adding them again. |

The result separates the desired received level, selected background, each source's received and overlap-adjusted power, original link SNR, and scenario SINR. For the first two policies, with powers in dBm converted to linear milliwatts (`10^(dBm/10)`), `SINR (dB) = desired (dBm) − 10 log10(background_mW + sum(overlap × interferer_mW))`. For the third policy, SINR uses the selected background directly to avoid counting a measured interferer twice. Unknown source paths remain visible even when a measured floor already includes them.

An interfering transmitter does not need a noise measurement for its predicted power at the receiver. Its propagation path and antenna response determine that power; the scenario receiver's selected background supplies the noise term. Requested unavailable atmospheric inputs still prevent a modeled desired background from being reported as complete, while compatible measured totals retain precedence.

SINR describes the desired transmitter's signal at the scenario receiver. Missing noise information at the desired transmitter's unused reverse receiver does not invalidate that forward calculation. When the strict two-way noise report is unavailable, `legacy_link` is `null` and `legacy_link_unavailable_reason` explains why; `scenario.legacy_snr_db` still reports the valid forward selected-floor SNR. If both receiver references are known, the complete legacy link report is retained unchanged. Missing required RF path data or an incomplete background at the actual scenario receiver still prevents a valid scenario result.

These are bounded planning scenarios. They do not predict adjacent-channel interference, front-end overload, intermodulation, scheduling, receiver capture, or packet delivery probability. The result records the authored scenario and settings; it does not silently reinterpret existing fade margins as SINR.
