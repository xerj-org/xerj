#!/usr/bin/env python3
"""Run the stage-1 driver with a local stand-in for one Harbor cell."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent


@unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "requires bash")
class StageOneTests(unittest.TestCase):
    def test_attempts_all_cells_and_reports_failure(self):
        for failed_arm, expected_code in (("", 0), ("native", 1)):
            with self.subTest(failed_arm=failed_arm), tempfile.TemporaryDirectory() as td:
                root = Path(td)
                for name in ("stage1.sh", "stage1-tasks.txt"):
                    shutil.copyfile(HERE / name, root / name)
                stub = root / "run_matrix.sh"
                stub.write_text(
                    '#!/usr/bin/env bash\n'
                    'printf "%s\\n" "$2.$3" >> "$CALLS"\n'
                    '[[ "$3" != "$FAILED_ARM" ]]\n'
                )
                stub.chmod(0o700)
                calls = root / "calls"
                result = subprocess.run(
                    ["bash", str(root / "stage1.sh")],
                    env={**os.environ, "MODELS": "fixture", "ARMS": "native xerj xerj-tuned",
                         "CALLS": str(calls), "FAILED_ARM": failed_arm},
                    capture_output=True, text=True,
                )
                self.assertTrue(calls.is_file(), result.stderr)
                self.assertEqual(calls.read_text().splitlines(),
                                 ["fixture.native", "fixture.xerj", "fixture.xerj-tuned"])
                self.assertEqual(result.returncode, expected_code, result.stderr)
                self.assertEqual(result.stderr.count("non-zero"), bool(failed_arm))


if __name__ == "__main__":
    unittest.main()
