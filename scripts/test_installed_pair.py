# SPDX-License-Identifier: AGPL-3.0-or-later
"""Exercise the optional installed-file check without executing fixture binaries."""

import os
from pathlib import Path
import runpy
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch


class InstalledPairTest(unittest.TestCase):
    def test_check_both_files_before_launch_and_again_after_the_reads(self):
        script = Path(__file__).with_name("test-release-mcp-pair.py")
        main = runpy.run_path(str(script))["main"]
        suffix = ".exe" if os.name == "nt" else ""
        with TemporaryDirectory() as temp:
            installed = Path(temp) / "installed"
            source = Path(temp) / "trusted build"
            for directory in (installed, source):
                directory.mkdir()
                for name in ("aden", "aden-mcp"):
                    (directory / (name + suffix)).write_bytes(b"first")
            bridge = installed / ("aden-mcp" + suffix)
            command = [str(script), str(installed), "1.0", "--reference-dir", str(source)]

            def version(args, **kwargs):
                return f"{args[0].stem} 1.0\n"

            def source_read(*args):
                bridge.write_bytes(b"other")
                return {"file": "lib.rs", "start_line": 2, "end_line": 2,
                        "source_hash": "fixture",
                        "text": "pub fn paired_release_definition() -> u32 { 42 }"}

            with patch.object(sys, "argv", command), \
                    patch("subprocess.check_output", side_effect=version) as launch, \
                    patch.dict(main.__globals__, read_over_mcp=source_read):
                bridge.write_bytes(b"other")
                with self.assertRaisesRegex(SystemExit, "aden-mcp.*differs"):
                    main()
                launch.assert_not_called()
                bridge.write_bytes(b"first")
                with self.assertRaisesRegex(SystemExit, "aden-mcp.*differs"):
                    main()
                self.assertEqual(launch.call_count, 2)


if __name__ == "__main__":
    unittest.main()
