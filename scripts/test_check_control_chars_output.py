# SPDX-License-Identifier: GPL-3.0-or-later
"""scripts/check-control-chars.py where its output cannot carry every character: `python -m unittest discover scripts`.

The script and test_check_control_chars.py are appkit's files, word for word; what takt tests beyond them is here.
"""

import os
import pathlib
import subprocess
import sys
import tempfile
import unittest


class OutsideTheCodePage(unittest.TestCase):
    """The script as a process whose standard output is cp1252, what a redirected output has on Windows."""

    def test_a_file_name_outside_the_code_page_does_not_end_the_run(self):
        # U+276F, built from its number: cp1252 has no such character.
        arrow = chr(0x276F)
        script = pathlib.Path(__file__).resolve().with_name("check-control-chars.py")
        env = {k: v for k, v in os.environ.items() if k != "PYTHONUTF8"}
        env["PYTHONIOENCODING"] = "cp1252"
        with tempfile.TemporaryDirectory() as folder:
            for name in (arrow + ".md", "z.md"):
                (pathlib.Path(folder) / name).write_bytes(b"a" + bytes([1]))
            subprocess.run(["git", "init", "-q"], cwd=folder, check=True, capture_output=True)
            subprocess.run(["git", "add", "-A"], cwd=folder, check=True, capture_output=True)
            done = subprocess.run([sys.executable, str(script)], cwd=folder, env=env, capture_output=True)
        out, err = done.stdout.decode("cp1252"), done.stderr.decode("cp1252")
        self.assertNotIn("Traceback", err)
        self.assertEqual(done.returncode, 1, out + err)
        self.assertIn(ascii(arrow).strip("'") + ".md:1: U+0001", out)
        self.assertIn("z.md:1: U+0001", out)


if __name__ == "__main__":
    unittest.main()
