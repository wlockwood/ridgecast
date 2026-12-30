# Display units

On the first launch of a new RidgeCast installation, choose **Metric** or
**US customary**. Change this later under **Settings → Application Preferences →
Distance and height units**.

Distance, height, area, and density readouts put the selected system first and
show the equivalent in parentheses:

- **Metric**: `m` (heights and distances below 1 km), `km` (distances ≥ 1 km and long distances), `km²` (area), `dB/m`, and `people/km²`.
- **US customary**: `ft` (heights and distances below 1 mi), `mi` (distances ≥ 1 mi and long distances), `mi²` (area), `dB/ft`, and `people/mi²`.

Click a distance or height field to type a value in your selected units. The
numeric fields use the same physical limits in either unit system. Opening a
network preserves its stored values. Geodata source titles such as **3m** and **10m**
retain their names because those numbers identify the source data.

Radio and terrain controls follow the same choice:

- In **Complete P.1812 outdoor assumptions**, the prediction resolution and the
  TX and RX coast distance fields are shown and edited in your chosen unit
  (meters or feet for resolution, kilometers or miles for coast distance). Prediction resolution stays stored in meters and coast distances stay stored in kilometers; a value changes only when you edit it.
- A terrain source's vertical offset, the Task Readiness profile spacing, and
  the Site Finder quality tooltips show your chosen unit.
- The Height Study range message ("Enter a lower height of at least ...") names
  the limits in your chosen unit first.
- System profile summaries, such as `20'/6m` (US customary) or `6m/20'`
  (metric), put the antenna height in your chosen unit first. Each height is
  rounded to a whole number in both units, so a 6 m antenna reads as `20'`
  although it is 19.7 ft. The summaries appear wherever you pick a system: the
  node editor, bulk edit, the node-source import role pickers, and the
  amateur-radio RF system selector, plus the Systems Manager headings and its
  **Add Built-in System…** menu.

RidgeCast stores network and calculation values in metric units. Choosing a
display unit preserves the saved coverage radius, coverage and Site Finder
resolution, and Test Radio antenna height. These values change when you edit
their controls.

Network files and interchange fields with unit names in their format, such as
`coverage_range_m` or `$range_km`, retain those units. The display preference
does not rewrite the meaning of imported or exported data.
