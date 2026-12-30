# Compare a drive test with the model

> **Experimental.** Switch to **Experimental** mode to use this. Verify its results before acting on them.

Open **Analysis → Drive Test**. Use a separate log for each frequency and receiver setup.
Set the network frequency and the coverage test receiver's antenna, losses and height to
match the trip. Prepare terrain and any enabled obstruction sources along the paths first.
The comparison uses cached data even when downloads are allowed.

## Bring in readings

Choose **Import CSV or GPX**. Files must be UTF-8 and at most 8 MiB, with up to
25,000 readings, 64 columns, 400,000 cells and 512 bytes per value. A CSV might look like this.

```csv
latitude,longitude,source_node_id,rssi_dbm,snr_db,time
47.63,-122.31,17,-94,6,2026-09-01T14:03:00Z
47.64,-122.30,17,-98,2,2026-09-01T14:04:00Z
```

GPX can use track, route or waypoint elements with decimal `lat` and `lon`
attributes. Put the measurements in simple child fields or inside `extensions`.

```xml
<gpx xmlns:rx="urn:receiver"><wpt lat="47.63" lon="-122.31">
  <extensions><rx:rssi>-94</rx:rssi><rx:source>17</rx:source></extensions>
</wpt></gpx>
```

Field names in a point must be unique after dropping namespace prefixes and
lowercasing. DTDs, entity references and CDATA are unsupported.

1. Confirm the column assignments. Use WGS84 decimal degrees with west and south negative.
   Each row needs RSSI (signal in dBm), SNR (signal above noise in dB), or both.
   Leave unrelated columns unmapped. Timestamps are optional labels.
2. Use the numeric RidgeCast transmitter ID. Select a single node on the map to
   supply the source where the ID is absent. An unknown ID is excluded.
3. Choose one measurement and press **Compare**. For SNR, enter the measured
   receiver noise floor. The initial −120 dBm is only an example.
   Predicted SNR equals predicted received signal minus that floor.
4. Review exclusions. Invalid input stops the import or comparison. A missing
   reading for the chosen metric, a path over 500 km, unavailable source or
   incomplete required path data can leave a row out of the fit.

## Read the result

The residual is observed minus predicted. Red points are more than 3 dB weaker
than expected. Green points fall within 3 dB and blue points are more than 3 dB
stronger. Close the window to see the 2D map, then hover a point for its readings.
Reopen Drive Test to hide the overlay or **Clear log**. The map and scatter plot
sample at regular row intervals when there are more than 1,500 comparisons.
The file and readings stay out of the saved network.

All comparable readings count equally, including repeats. Bias is the mean
residual. RMSE is the square root of the mean squared residual. Scatter is the
population standard deviation around the bias. The histogram rounds to whole
dB and puts both tails in the respective end bars at ±20 dB.

## Save a correction only if it generalizes

For a transmitter using a saved system, RidgeCast proposes the current system
offset plus that system's mean residual. If the prediction is 4 dB too strong
and the old offset is +1 dB, the proposal is −3 dB. Offsets must be within ±60 dB.

On a writable local network, **Set offset** changes predicted signal for
**every transmitter using that system**, including sites with radio overrides.
It leaves transmitter power, EIRP, receiver sensitivity and regulatory checks
unchanged. The link budget shows the correction separately. Use **Undo** to
revert it or **Clear correction** in the radio systems manager to remove it.
Save the network to keep the change.

Validate on a different trip. A busy street with repeated readings can dominate
the result. A single offset cannot separate receiver calibration, antenna
orientation, noise, obstructions, missing weak packets and model error.
