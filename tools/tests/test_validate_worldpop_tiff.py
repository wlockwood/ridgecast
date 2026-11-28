"""Run: python tools/tests/test_validate_worldpop_tiff.py (standard library only)."""
import importlib.util
import random
import struct
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True
VALIDATOR = Path(__file__).resolve().parents[1] / "validate_worldpop_tiff.py"


def write_fixture(path, *, endian="<", big=False, width=16, height=16,
                  compression=1, sample_format=3, crs=4326, georeference=True,
                  west=100, north=10, mixed_layout=False, tiled=False):
    """A small single-strip float32 GeoTIFF, with no external image dependency."""
    slot = 8 if big else 4
    tags = {
        256: (4, [width]), 257: (4, [height]), 258: (3, [32]),
        259: (3, [compression]), 262: (3, [1]), 273: (16 if big else 4, [0]),
        277: (3, [1]), 278: (4, [height]), 279: (16 if big else 4, [width * height * 4]),
        339: (3, [sample_format]),
        34735: (3, [1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, crs]),
    }
    if georeference:
        tags[33550] = (12, [1 / 1200, 1 / 1200, 0])
        tags[33922] = (12, [0, 0, 0, west, north, 0])
    if mixed_layout or tiled:
        tags.update({322: (4, [width]), 323: (4, [height]),
                     324: (16 if big else 4, [0]), 325: (4, [width * height * 4])})
        if not mixed_layout:
            for tag in (273, 278, 279):
                del tags[tag]
    header_size, entry_size, count_size = (16, 20, 8) if big else (8, 12, 2)
    data_offset = header_size + count_size + len(tags) * entry_size + slot
    extras = bytearray()
    entries = []
    for tag, (kind, values) in sorted(tags.items()):
        data = struct.pack(endian + {3: "H", 4: "I", 12: "d", 16: "Q"}[kind] * len(values), *values)
        if len(data) > slot:
            value = struct.pack(endian + ("Q" if big else "I"), data_offset + len(extras))
            extras.extend(data)
        else:
            value = data.ljust(slot, b"\0")
        entries.append((tag, struct.pack(endian + ("HHQ" if big else "HHI"), tag, kind, len(values)) + value))
    pixel_offset = data_offset + len(extras)
    entries = [entry[:-slot] + struct.pack(endian + ("Q" if big else "I"), pixel_offset)
               if tag in (273, 324) else entry for tag, entry in entries]
    marker = b"II" if endian == "<" else b"MM"
    header = marker + (struct.pack(endian + "HHHQ", 43, 8, 0, 16) if big else struct.pack(endian + "HI", 42, 8))
    directory = struct.pack(endian + ("Q" if big else "H"), len(tags)) + b"".join(entries) + b"\0" * slot
    Path(path).write_bytes(header + directory + extras + random.Random(42).randbytes(width * height * 4))


class CompatibilityTests(unittest.TestCase):
    def setUp(self):
        self.assertTrue(VALIDATOR.is_file(), "WorldPop TIFF compatibility validator is missing")
        spec = importlib.util.spec_from_file_location("worldpop_validator", VALIDATOR)
        self.validator = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.validator)
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.path = Path(self.scratch.name) / "aus_ppp_2020_UNadj_constrained.tif"

    def test_classic_and_big_tiff_in_both_byte_orders(self):
        for big in (False, True):
            for endian in ("<", ">"):
                with self.subTest(big=big, endian=endian):
                    write_fixture(self.path, big=big, endian=endian)
                    info = self.validator.validate(self.path)
                    self.assertEqual((info["width"], info["height"]), (16, 16))

    def test_html_download_is_rejected(self):
        self.path.write_text("<html>download failed</html>")
        with self.assertRaisesRegex(ValueError, "TIFF"):
            self.validator.validate(self.path)

    def test_truncated_pixel_data_is_rejected(self):
        write_fixture(self.path)
        self.path.write_bytes(self.path.read_bytes()[:-1])
        with self.assertRaisesRegex(ValueError, "(range|truncated)"):
            self.validator.validate(self.path)

    def test_incompatible_metadata_is_rejected(self):
        for options, message in [({"crs": 3857}, "WGS"),
                                 ({"sample_format": 1}, "float32"),
                                 ({"compression": 50000}, "compression"),
                                 ({"georeference": False}, "georeferenc"),
                                 ({"width": 0}, "dimensions")]:
            with self.subTest(options=options):
                write_fixture(self.path, **options)
                with self.assertRaisesRegex(ValueError, message):
                    self.validator.validate(self.path)

    def test_corrupt_directory_pointer_is_rejected(self):
        write_fixture(self.path)
        data = bytearray(self.path.read_bytes())
        data[4:8] = struct.pack("<I", 0xFFFFFFFF)
        self.path.write_bytes(data)
        with self.assertRaisesRegex(ValueError, "(range|truncated)"):
            self.validator.validate(self.path)

    def test_padding_across_antimeridian_is_accepted(self):
        write_fixture(self.path, west=179.99958, tiled=True)
        self.assertEqual(self.validator.validate(self.path)["width"], 16)

    def test_invalid_longitude_origin_is_rejected(self):
        write_fixture(self.path, west=190)
        with self.assertRaisesRegex(ValueError, "longitude/latitude"):
            self.validator.validate(self.path)

    def test_mixed_strip_and_tile_storage_is_rejected(self):
        write_fixture(self.path, mixed_layout=True)
        with self.assertRaisesRegex(ValueError, "mix"):
            self.validator.validate(self.path)

    def test_uncompressed_block_too_short_is_rejected(self):
        write_fixture(self.path)
        data = bytearray(self.path.read_bytes())
        count = struct.unpack_from("<H", data, 8)[0]
        for entry in range(10, 10 + count * 12, 12):
            if struct.unpack_from("<H", data, entry)[0] == 279:
                struct.pack_into("<I", data, entry + 8, 1)
        self.path.write_bytes(data[:-1023])
        with self.assertRaisesRegex(ValueError, "uncompressed"):
            self.validator.validate(self.path)

    def test_strip_cannot_claim_tile_padding(self):
        write_fixture(self.path, north=-89.995)
        with self.assertRaisesRegex(ValueError, "longitude/latitude"):
            self.validator.validate(self.path)


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--write-fixture":
        large = len(sys.argv) > 3 and sys.argv[3] == "--large"
        write_fixture(sys.argv[2], width=1024 if large else 16, height=513 if large else 16)
    else:
        unittest.main()
