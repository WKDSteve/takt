-- SPDX-License-Identifier: GPL-3.0-or-later
-- F4 saves the diagnostics (a file and the clipboard), `?` shows the list of keys:
--   testing sheets step diagnostics-window
-- What it replaces of the hand run of the overlay. The sheet reads the real clipboard of the machine (testing.nvim
-- keeps what it holds and puts it back). TEMP of the app is the folder of the run, so the saved file goes with it.
-- Needs sheet-driver of appkit with `press` (level 2); skipped in the CI. Not yet run on a machine.
return {
    id = "takt.diagnostics-window",
    feature = "takt.window-diagnostics",
    task = "takt/handabnahme-overlay-drag-drop-installer",
    title = "takt: F4 saves the diagnostics to a file and the clipboard, ? lists the keys",
    engine = "desktop",
    app = "takt-diagnostics",
    clipboard = "real",
    sizes = { { cols = 1280, rows = 800 } },
    steps = {
        { wait = { name = "Pause" }, timeout = 20000, note = "the window is there and plays" },
        { press = "F3", note = "F3 shows the overlay" },
        { wait = { contains = "Diagnostics (F3 hides" }, note = "the overlay is there" },
        { press = "F4", note = "F4 saves" },
        { wait = { contains = "saved: " }, timeout = 5000, note = "the overlay names the file it wrote" },
        { clipboard = "text", match = "^takt diagnostics at ", note = "the same text is in the clipboard" },
        { shot = "saved" },
        { press = "?", note = "the list of keys" },
        { wait = { contains = "save the diagnostics (clipboard and a file)" }, note = "the line of F4 is in it" },
        { shot = "keys" },
        { press = "?", note = "and away again" },
        { press = "Escape", note = "Escape quits" },
        { exit = 0, timeout = 10000, note = "the player ended with success" },
    },
    judge = {
        "in the picture saved: the overlay shows the error histogram, the anchor age, xruns, CPU and memory, and under them the line saved: with a path",
        "in the picture keys: the window Keys with the keys and the mouse actions, readable",
    },
    manual = {
        "drag one file, several files and a folder from the Explorer onto the window, with and without Shift (replace against append)",
        "download the rolling zip latest and SHA256SUMS in a browser, compare with Get-FileHash, unpack and run takt-player.exe --install --desktop-shortcut | Out-Host: SmartScreen asks what the README says, start menu entry with icon, desktop link, entry under Settings > Apps; remove it there and see that everything is gone",
        "start from the start menu entry: no console window; without a graphics device a message box and takt-player.log in the folder for temporary files",
        "scripts/build-install.ps1 with TAKT_LIBMPV_DIR: libmpv-2.dll lies beside the installed program, which plays without libmpv in PATH",
    },
}
