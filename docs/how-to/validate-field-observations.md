# Test a receiver adjustment on withheld observations

> **Experimental.** Switch to **Experimental** mode to use this. Verify its results before acting on them.

Does a receiver consistently hear stronger signals than RidgeCast predicts?
Reserve some observations, estimate one correction from the others, then
compare both predictions against the reserved observations. A correction
can also absorb errors in the transmitter, terrain or antenna assumptions.

## Reserve a test before viewing errors

1. In **Experimental** mode, open **Analysis → Field Evidence…** and
   [load an authorized recording and review the station matches](compare-waev-observations.md#review-field-evidence).
   Use a recording that has never informed the model, receiver choice or
   adjustment. Prepare cached terrain in advance. Leave **Compare predictions**
   alone until the test is complete.
2. Use **Previous** or **Next** to select the receiving station. Open
   **Reserve observations before comparing**. Check the receiver's numeric
   project ID. Choose one question from the table below.
3. Confirm the recording is fresh and choose **Test receiver offset**.
   RidgeCast freezes the station matches, settings and groups before
   calculating the baseline. Give the program up to 16,384 receptions and
   transmissions combined. The [comparison limits](compare-waev-observations.md#compare-predictions)
   still apply, including the limit of 4,096 distinct directional paths.
4. Check the support counts and inspect individual **Reception** numbers in
   source order. Save the result, including any negative finding, with
   **Save private validation…**.

While the test is pending, another received-power comparison or validation
of the same recording must wait. If cached terrain or land cover changes
before the result appears, wait for the update and freeze the split again.
The discarded result releases the reservation, as does canceling the test.
A result already shown becomes historical when its data changes. Its
recording stays spent even if you change a match or load it again.

| Question | What RidgeCast reserves |
| --- | --- |
| **Unseen links** | Both directions of an unordered radio pair travel together. Sorted pairs numbered 1, 6, 11 and so on are withheld. |
| **Unseen peer sites** | All radios at a peer site travel together. The same selection rule applies to sorted peer groups. Each ungrouped radio counts separately, so check site membership first. |
| **Later UTC days** | The last fifth of distinct UTC dates, rounded up. An earlier day may contain the same pair. Waev aggregates have no event dates for this test. |

Only exchanges involving the chosen radio define groups. Only received
strengths **at** that radio on its configured frequency enter the fit.
Missing timestamps or clock bounds above 1,000 ms or unknown bounds exclude
dated comparisons. To avoid splitting an exchange across midnight, the date
test leaves a margin of two seconds plus twice the clock error on both sides
of each UTC day boundary. Reused packet IDs spanning groups are excluded, as
are duplicate reports of one identified attempt in a direction. Provide
consistent packet and attempt IDs. Without them RidgeCast cannot detect every
duplicate. Both predictions use the same eligible rows. Check units before
import. The broad accepted power range of −500 through +200 dBm catches
extreme entries but cannot detect every unit mistake.

## Read the report

At least four training groups and two withheld groups must have usable
measurements. Each training group contributes its median **observed minus
predicted** power. The median across those groups, limited to ±12 dB, is
added to predicted received power. A positive offset raises the prediction.
Withheld observations never determine its value.

For an invented example, suppose four training groups give a +6 dB offset.
Two withheld groups each contain one reception.

| Peer | Observed | Baseline | Adjusted | Absolute error before → after |
| --- | ---: | ---: | ---: | ---: |
| A | −74 dBm | −80 dBm | −74 dBm | 6 → 0 dB |
| B | −76 dBm | −80 dBm | −74 dBm | 4 → 2 dB |

Mean absolute error falls from 5 to 1 dB. The gains are 6 and 2 dB, so
the reported gain is 4 dB and the group standard error is 2 dB. Each group
has equal weight regardless of its number of receptions. Standard error
is the sample standard deviation of group gains divided by the square root
of the group count. Few groups or shared conditions can make it misleading.
This example demonstrates the calculation. It gives no evidence of actual
receiver accuracy, packet delivery or collisions.

If every withheld group improves, review the evidence and check **Use reviewed
offset in this scenario preview** to see adjusted power for the selected
receiver. Clear the box to undo. A tie or regression in any group blocks the
preview. Project settings, defaults and comparison CSV stay unchanged.

## Reopen privately

**Open private validation…** reads a v1 JSON Lines file as historical evidence.
It cannot activate the preview. The file contains the model, hypothesis,
numeric IDs, source and split fingerprints, baseline fingerprint, uncertainty
bounds, evaluation time, groups, predictions, measurements and exclusions.
Dates and signal patterns may identify people. Keep this file and the
original recording private. For a more limited export, use the
[station summary or redacted comparison CSV](compare-waev-observations.md#review-field-evidence)
after the test and check sharing rights separately.

Viewing usable training or withheld rows spends the received-power evidence,
even if support proves insufficient. Inspecting the full set of received-power
errors also spends it. An accepted delivery-only comparison spends delivery
evidence for [replay](../reference/packet-simulation.md#why-a-recording-may-be-insufficient)
and leaves any uninspected received-power evidence available for adjustment.
RidgeCast remembers the file fingerprint in this process. Opening a saved
validation restores its spent received-power status. The session can track up
to 4,096 reserved or spent recordings. At that limit, RidgeCast declines new
tests and comparisons that reveal outcomes and retains the history. A new
session, reformatted file or overlapping recording may bypass that check.
Keep a record of previous tests and collect independent evidence for any
changed hypothesis.
