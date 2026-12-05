#!/usr/bin/env python3
"""Qube-only advertised display contract; keep half descriptors unchanged."""
from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parents[1]

class ClassicQubeDisplay(unittest.TestCase):
    def test_qube_owner_wraps_existing_persistence(self):
        build = (ROOT / 'keyboards/classic_qube/build.rs').read_text()
        self.assertIn('crate::qube_settings::vial_device_settings', build)
        self.assertIn('"Qube display"', build)
        self.assertIn('336', build)
        main = (ROOT / 'keyboards/classic_qube/src/qube.rs').read_text()
        self.assertIn('mod qube_settings;', main)

if __name__ == '__main__':
    unittest.main()
