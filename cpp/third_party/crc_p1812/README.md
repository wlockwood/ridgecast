CRC Canada outdoor P.1812 backend
===============================

These sources come from [crc-covlib](https://github.com/ic-crc/crc-covlib/tree/62e7b871e28db6aaa93ab2e3864d9f89dd147a68/src), pinned commit `62e7b871e28db6aaa93ab2e3864d9f89dd147a68`. They implement the complete outdoor P.1812-7 method, using P.1812-6 troposcatter equation 44 as [advised by ITU for P.1812-7](https://www.itu.int/rec/R-REC-P.1812-7-202308-S/en). The optional indoor building-entry correction and alternative attachment 3 spherical-earth approximation are outside this outdoor contract. Standard delta-Bullington/spherical-earth diffraction, line of sight, ducting/layer reflection, corrected troposcatter, mechanism combination, representative clutter and time/location statistics are included.

The MIT license is retained in `LICENSE.txt` and source headers. Files here are not among crc-covlib's separately licensed NTIA components. `SOURCE_SHA256.json` records the shipped file hashes. Two portability-only changes were made on 2026-10-02: include `<string>` in `ITURP_DigitalMaps.cpp`; explicitly capture constexpr coefficients in the `_I` lambda in `ITURP_452_1812_common.cpp`. No equations were changed.

Digital map loading code is retained to link the upstream implementation. RidgeCast always supplies explicit DN/N0 and a validated explicit uniform or mixed-zone profile. No ITU digital maps are redistributed or automatically fetched. Automatic coast distances, when unspecified, derive from the explicit zone/distance profiles, not geographic guesses.

The 19 ITU-approved MATLAB validation profiles at `tests/fixtures/p1812_complete` are byte-identical to the pinned official reference repository. Running the independent native driver gave 63 passes, zero failures and maximum absolute loss error `4.48192452e-08 dB` against those stored reference results. Rust CXX transport must pass the same cases before enabling the application selector.
