-- SPDX-License-Identifier: GPL-3.0-or-later
-- The Linux archive on a real Linux desktop. Questions for a person only, nothing is started:
--   testing sheets step linux-desktop
-- Blocked as an automated sheet: desktop sheets read Windows windows (no sheet-driver for Linux yet), and no
-- machine hears the sound. Packing, install, update and uninstall of the archive are checked in the CI
-- (scripts/test-release.sh).
return {
    id = "takt.linux-desktop",
    task = "takt/abnahme-linux-archiv-installieren-und-den-player-auf-einem",
    title = "takt: the Linux archive installs and the player opens on a real desktop",
    engine = "manual",
    manual = {
        "gh release download latest -R WKDSteve/takt -p takt-linux-x86_64.tar.gz -p SHA256SUMS: the sum fits; unpack into a new folder and run ./install.sh",
        "takt-player is in ~/.local/bin, the menu entry Takt is there and starts the player: a window with the test picture, F3 shows the overlay (X11 and Wayland)",
        "./install.sh again runs without an error; ~/.local/share/takt/uninstall.sh removes program and menu entry",
        "a start that fails for a missing system library (libasound2, libdbus-1-3, Vulkan, GL) is covered by release-readme-unix.md",
    },
}
