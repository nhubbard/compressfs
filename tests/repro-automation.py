#!/usr/bin/env python3

import importlib.util
import os
from pathlib import Path
import sys
import unittest
from unittest import mock


SCRIPT = Path(__file__).parents[1] / "tools" / "automate-import-repro-run.py"
sys.path.insert(0, str(SCRIPT.parent))
SPEC = importlib.util.spec_from_file_location("automate_import_repro_run", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class ReplayCommandTests(unittest.TestCase):
    def test_buffer_default_fits_guest(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            command = MODULE.guest_replay_command(10)
        self.assertIn("CFS_BUFFER_MIB=4096", command)

    def test_buffer_override_is_preserved(self):
        with mock.patch.dict(os.environ, {"CFS_BUFFER_MIB": "8192"}, clear=True):
            command = MODULE.guest_replay_command(10)
        self.assertIn("CFS_BUFFER_MIB=8192", command)
        self.assertNotIn("CFS_BUFFER_MIB=4096", command)


if __name__ == "__main__":
    unittest.main()
