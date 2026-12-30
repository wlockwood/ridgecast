# Coordinate repeaters

> **Experimental.** Switch to **Experimental** mode to use this. Verify its results before acting on them.

## Enter a channel

In **Radio Systems Manager** enable **Local repeater record** to share a
channel across sites. In the node editor, switch to Experimental and open
**Repeater directory** to enable the same control for one site. Clear the
local choice to inherit again.
These settings belong to the saved network and support undo and redo.

The **output** is what the repeater transmits. The **input** is what it
receives. Enter the output first, then the input or the signed offset in
MHz. For a repeater transmitting at 146.940 MHz with a −0.600 MHz shift,
the input is 146.340 MHz. Changing the output keeps the input fixed.
Type frequencies and the signed offset in MHz, for example `146.625` and
`-0.600`. RidgeCast stores frequencies to the nearest Hz. Setting the same frequency for
both directions represents simplex.

Choose one access method for the logical channel. Options are open analog,
CTCSS in Hz to one decimal place, three DCS digits from 0 to 7, DMR color
code 0–15, or a three-digit hexadecimal P25 network access code (NAC).
For a mixed-mode site use separate records. These settings describe a
directory entry. Set the [radio carrier](../reference/nodes-and-systems.md#radios-at-the-same-site)
for propagation or leave it at the network default.

## Paste a directory

Use **Edit → Bulk Add Nodes by Coordinates… → Table Columns**. For example,

```csv
name,lat,lon,output_mhz,offset_mhz,ctcss,dmr_color
Ridge,47.25,-122.50,146.940,-0.600,88.5,
Valley,47.35,-122.55,445.000,5.000,,3
```

Map the coordinate and repeater columns in the preview. You can substitute
`input_mhz` for `offset_mhz`. Omitting both gives simplex. Use at most one
of `ctcss`, `dcs`, `dmr_color` or `p25_nac` per row. Blank access means open.
These names also work as [Bulk Add tags](../reference/controls-and-shortcuts.md#bulk-add-tags).
A malformed channel reports a problem and leaves the local repeater record
unset. Other valid site fields still import. Check system inheritance.

## Look for conflicts

1. For spatial evidence, calculate coverage with retained directional
   margins such as **Best Unit**. Choose a network frequency representative
   of the channels under review.
2. In **Experimental** mode, open **Analysis → Analysis Results → Repeater coordination**.
   Set the fallback separation (initially 50 km). Set minimum link margin
   under **Assumptions**.
3. Run **Repeater Conflicts** here or under **Analysis → Network Health**.
   Copy the report as CSV or JSON from Analysis Results.

The report compares equal output channels using transmitter margins and
equal input channels using receiver margins. When each site has directional
data, a warning requires at least one retained cell meeting the margin
threshold for both. If either site lacks that direction, the report uses
distance alone and says so. It counts input and output comparisons separately.
Matching codes and open analog access are highlighted. Different tones
can still suffer interference.

The report uses the grid available at run time. Rerun after changing coverage.
Partial grids can miss overlap. A common cell cannot predict actual
interference or simultaneous activity. The screen omits adjacent channels,
input-to-output pairs, separate output tones and mixed-channel interactions.
To bound work it stops with an explanation above 50,000 co-channel comparisons,
eight million qualifying site cells or 50 million cell comparisons.

## Export to CHIRP

Choose **File → Export → Repeaters to CHIRP CSV…**. This includes enabled,
non-marker repeaters, including hidden stations, ordered by site ID. The
limit is 999 memories. The file menu offers cancellation during export.

Open the file as [CHIRP generic CSV](https://github.com/kk7ds/chirp/blob/master/chirp/drivers/generic_csv.py).
The memory frequency is the repeater output. Duplex and offset describe the
subscriber transmit shift. Open, transmit CTCSS and normal-polarity DCS use
FM. DCS uses the same code for receive and transmit. The tuning step is
5 kHz. Names are capped at 128 characters and spreadsheet formula prefixes
are escaped. Verify frequency steps, tones and supported modes on the actual
radio. [Generic CSV fields](https://github.com/kk7ds/chirp/blob/master/chirp/chirp_common.py)
carry DMR and P25 modes with the color code or NAC **in the comment only**.
Configure digital access, talkgroups and slots separately.
