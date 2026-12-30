"""Rehearse a local catalog switch without writing to a mirror or app cache."""
import hashlib
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from worldpop_inventory import inventory
from test_validate_worldpop_tiff import write_fixture


class LocalMirrorTest(unittest.TestCase):
    def test_previous_manifest_round_trip(self):
        with tempfile.TemporaryDirectory() as root:
            stage = Path(root) / "stage"
            stage.mkdir()
            tile = stage / "mex_ppp_2020_UNadj_constrained.tif"
            write_fixture(tile, west=-99, north=20)
            original = tile.read_bytes()
            old = inventory(stage)
            self.assertEqual(old["schema"], 1)
            row = next(r for r in old["countries"] if r["iso3"] == "MEX")
            self.assertEqual(row["sha256"], hashlib.sha256(original).hexdigest())
            self.assertEqual(row["bytes"], len(original))
            self.assertIsNone(row["expected_people"])
            self.assertEqual(row["distribution_permission"], "unverified")
            self.assertIsNone(row["user_requests"])
            previous = Path(root) / "previous.json"
            previous.write_text(json.dumps(old), encoding="utf-8")
            active = Path(root) / "active.json"
            write_fixture(tile, west=-99.5, north=20)
            active.write_text(json.dumps(inventory(stage)), encoding="utf-8")
            self.assertNotEqual(previous.read_bytes(), active.read_bytes())
            tile.write_bytes(original[:-1])
            with self.assertRaises(ValueError):
                inventory(stage)
            tile.rename(stage / "mex_ppp_2020.tif")
            missing = inventory(stage)
            self.assertEqual(missing["staged_files"], 0)
            self.assertEqual(missing["missing_catalog_files"], old["missing_catalog_files"] + 1)
            tile.write_bytes(original)
            active.write_bytes(previous.read_bytes())
            self.assertEqual(json.loads(active.read_bytes()), inventory(stage))


if __name__ == "__main__":
    unittest.main()
