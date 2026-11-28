ITU atmospheric noise coefficients
=================================

The embedded pack contains only `fakp`, `fakabp`, `dud` and `fam` atmospheric arrays from all twelve `P372/Data/COEFFxxW.txt` files in [ITU-R-HF](https://github.com/ITU-R-Study-Group-3/ITU-R-HF/tree/82017594a1c6cacfaa7e86954c4ae7b3a5825a3d), pinned revision `82017594a1c6cacfaa7e86954c4ae7b3a5825a3d`, P372 software version 14.3. No ionospheric coefficients are included. The source notice permits implementing and revising the Recommendations free from copyright assertions and provides the software without warranties; attribution is retained here. The unrelated `Common.h` header is not redistributed.

`itu-p372-14.3-manifest.json` records each original coefficient file SHA-256, format and pack hash. The binary is 313344 bytes with SHA-256 `2506c1abd5b49e0ef08ca19917479d72956007f790285f9fb1384878dca8d665`. The Rust runtime verifies both size and SHA-256 independently of authored settings. `prepare_coefficients.py` reproduces the pack from the pinned twelve files supplied in its input directory; it performs no network I/O.

The optional application contract is 20–30 MHz, explicit month and UTC hour, and an actual receiver latitude/longitude. Median atmospheric external noise is added in linear power to receiver and incidental man-made terms. Upper/lower decile curves follow the source software's 20 MHz clamp. This is one natural-noise component and does not imply ionospheric propagation, galactic-noise modeling or a complete expected HF floor. A compatible measured band floor keeps precedence.
