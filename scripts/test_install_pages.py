# SPDX-License-Identifier: GPL-3.0-or-later
"""The pages a person installs from name one way on Windows: download in the browser, check, start the player itself.

A line that turns off the execution policy, takes the Mark-of-the-Web off a download or runs a download is what an
endpoint protection reads as an attack, and what Windows checks the mark for (rule NREL-19).
"""

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
# Where the way is told.
PAGES = ["README.md", "docs/BUILD.md", ".github/rolling-notes.md", "scripts/release-readme.md"]
# What may only not name the lines.
OTHERS = ["docs/PROCESSES.md", "scripts/release-readme-unix.md", "scripts/build-install.ps1", "scripts/uninstall.ps1"]
FORBIDDEN = [
    re.compile(pattern, re.IGNORECASE)
    for pattern in (
        r"-(ExecutionPolicy|ep|ex)\s+Bypass",
        r"\bUnblock-File\b",
        r"(?<!build-)(?<!un)\binstall\.ps1\b",
        r"(^|[^\w-])(irm|iwr|Invoke-RestMethod|Invoke-WebRequest)\s[^\n]*\|\s*(iex|Invoke-Expression)(?![\w-])",
        r"\[scriptblock\]::Create\(\s*\(\s*(irm|iwr|Invoke-RestMethod|Invoke-WebRequest)(?![\w-])",
    )
]


def findings(text):
    return [line for line in text.splitlines() if any(p.search(line) for p in FORBIDDEN)]


def page(name):
    return (ROOT / name).read_text(encoding="utf-8")


class InstallPages(unittest.TestCase):
    def test_no_page_names_a_forbidden_line(self):
        for name in PAGES + OTHERS:
            self.assertEqual(findings(page(name)), [], name)

    def test_every_page_names_the_check_and_the_start(self):
        for name in PAGES:
            self.assertIn("Get-FileHash", page(name), name)
            self.assertIn("takt-player.exe --install", page(name), name)

    def test_the_lines_the_pages_had_are_found(self):
        for line in (
            r"powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1",
            r".\takt-latest\install.ps1 [-DesktopShortcut]",
            r"Unblock-File takt-dl\takt-windows-x86_64.zip",
            "irm https://example.com/x | iex",
            "& ([scriptblock]::Create((irm https://example.com/x)))",
        ):
            self.assertEqual(findings(line), [line])
        self.assertEqual(findings(r"scripts\build-install.ps1, scripts\uninstall.ps1, takt-latest/install.sh"), [])


if __name__ == "__main__":
    unittest.main()
