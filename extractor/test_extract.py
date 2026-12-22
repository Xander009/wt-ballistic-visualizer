"""Tests of extract.py: tank data, ground, water and sectors. Run: python -m unittest (in this folder)."""
import unittest

import numpy as np

import extract


class GunLimits(unittest.TestCase):
    def test_full_circle_without_a_table_is_only_the_pitch(self):
        self.assertEqual(extract.gun_limits({"limits": {"yaw": [-180.0, 180.0], "pitch": [-10.0, 25.0]}}), {"pitch": [-10.0, 25.0]})

    def test_casemate_keeps_its_traverse(self):
        self.assertEqual(extract.gun_limits({"limits": {"yaw": [-3.0, 7.0], "pitch": [-3.0, 22.0]}}), {"pitch": [-3.0, 22.0], "yaw": [-3.0, 7.0]})

    def test_table_rows_replace_the_pitch_and_the_plain_limits_fill_the_gaps(self):
        # ZBD-04: plain limits of 0..0, the real ones in the table; repeated keys arrive as a list of rows
        g = extract.gun_limits({"limits": {"yaw": [-180.0, 180.0], "pitch": [0.0, 0.0]},
                                "limitsTable": {"lim1": [[-180.0, -25.0, -5.0, 60.0], [-10.0, 145.0, -6.0, 60.0]], "lim2": [150.0, 140.0, 0.0, 1.0]}})
        self.assertEqual(g["pitch"], [-6.0, 60.0])  # what the gun has straight ahead
        self.assertEqual(g["rows"], [[-180.0, -25.0, -5.0, 60.0], [-10.0, 145.0, -6.0, 60.0], [-180.0, 180.0, 0.0, 0.0]])  # reversed row dropped

    def test_missing_limits_fall_back(self):
        self.assertEqual(extract.gun_limits({}), {"pitch": [-10.0, 20.0]})


class ShellDrag(unittest.TestCase):
    def test_a_shell_without_cx_gets_the_games_default(self):
        s = extract.shell_from_bullet({"speed": 665.0, "mass": 2.6, "caliber": 0.073}, "default")
        self.assertEqual((s["cx"], s["cxEst"]), (0.35, True))

    def test_a_stated_cx_is_kept(self):
        s = extract.shell_from_bullet({"speed": 900.0, "mass": 10.0, "caliber": 0.1, "Cx": 0.4}, "default")
        self.assertEqual(s["cx"], 0.4)
        self.assertNotIn("cxEst", s)


class Ground(unittest.TestCase):
    def test_land_above_the_heightmap_becomes_ground(self):
        h = np.array([[0, 65535], [0, 0]], np.uint16)  # 0 m and 10 m
        land = np.array([[4.0, 4.0], [-np.inf, 20.0]], np.float32)
        q, lo, hi = extract.merge_land(h, 0.0, 10.0, land)
        np.testing.assert_allclose(lo + q / 65535 * (hi - lo), [[4, 10], [0, 20]], atol=1e-3)

    def test_nothing_above_leaves_the_heightmap_as_it_is(self):
        h = np.array([[1, 65535]], np.uint16)
        q, lo, hi = extract.merge_land(h, 0.0, 10.0, np.full((1, 2), -5.0, np.float32))
        self.assertEqual((q.tolist(), lo, hi), (h.tolist(), 0.0, 10.0))


class Water(unittest.TestCase):
    def test_a_level_without_a_water_level_has_the_games_default_of_0(self):
        self.assertEqual(extract.water_level("hmapLodCount:i=6\n", -26.0), 0.0)

    def test_no_water_when_all_ground_is_above_it(self):
        self.assertIsNone(extract.water_level("water_level:r=10.0\n", 135.9))
        self.assertIsNone(extract.water_level("hmapLodCount:i=6\n", 180.8))

    def test_no_settings_no_water(self):
        self.assertIsNone(extract.water_level("", -26.0))


class Sectors(unittest.TestCase):
    def test_from_the_corner_the_level_names(self):
        t = "tankMapCoord0:p2=0.0, 0.0\ntankMapCoord1:p2=4096.0, 4096.0\ntankGridSteps:p2=130.0, 130.0\ntankGridZeroPoint:p2=1348.0, 2748.0\ntankGridSize:p2=1680.0, 1680.0\n"
        self.assertEqual(extract.sector_grid(t), [1348.0, 2748.0, 130.0, 1680.0])

    def test_else_from_the_maps_north_west_corner(self):
        t = "tankMapCoord0:p2=-2048.0, -2048.0\ntankMapCoord1:p2=2048.0, 2048.0\ntankGridSteps:p2=256.0, 256.0\ntankGridSize:p2=4096.0, 4096.0\n"
        self.assertEqual(extract.sector_grid(t), [-2048.0, 2048.0, 256.0, 4096.0])

    def test_the_levels_own_grid_not_one_of_a_nested_block(self):
        t = "tankMapCoord0:p2=1024.0, 0.0\ntankMapCoord1:p2=3072.0, 2048.0\ntankGridSteps:p2=204.0, 204.0\ntankGridSize:p2=2048.0, 2048.0\nx{\n  tankGridZeroPoint:p2=1815.0, 1760.0\n  tankGridSteps:p2=130.0, 130.0\n}\n"
        self.assertEqual(extract.sector_grid(t), [1024.0, 2048.0, 204.0, 2048.0])

    def test_the_grid_ends_at_the_maps_edge(self):
        t = "tankMapCoord0:p2=1024.0, 1024.0\ntankMapCoord1:p2=3072.0, 3072.0\ntankGridSteps:p2=204.0, 204.0\ntankGridSize:p2=4096.0, 4096.0\n"
        self.assertEqual(extract.sector_grid(t), [1024.0, 3072.0, 204.0, 2048.0])

    def test_none_without_steps(self):
        self.assertIsNone(extract.sector_grid("tankMapCoord0:p2=0.0, 0.0\n"))


if __name__ == "__main__":
    unittest.main()
