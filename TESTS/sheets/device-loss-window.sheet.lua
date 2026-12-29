-- SPDX-License-Identifier: GPL-3.0-or-later
-- The window loses its GPU device while it plays and closes by itself:
--   testing sheets step device-loss-window
-- What it replaces of a hand run: a lost device cannot be caused on purpose under real GPU load, so the app of this
-- sheet is started with TAKT_TEST_LOSE_DEVICE_AFTER_MS (render/loss.rs), which destroys the device of the window after
-- 4 s, as the GPU test of loss.rs does. The whole way in the real window of eframe is then run: the lost callback, the
-- window that draws nothing more and closes, and the exit code 1. What a step cannot read is the log: the line
-- "the GPU device was lost (...)" in takt-player.log in the folder for temporary files, and that no line
-- there says "panic": python scripts/check-device-loss-log.py, right after the sheet, reads both. Needs sheet-driver of
-- appkit. Not part of the CI. First run on 2026-12-29 (Vulkan): it found the abort the panic hook now prevents.
return {
    id = "takt.device-loss-window",
    feature = "takt.window-device-loss",
    task = "takt/takt-player-geraeteverlust-im-echten-fenster-per-sheet",
    title = "takt: a lost GPU device ends the window by itself with the exit code 1",
    engine = "desktop",
    app = "takt-device-loss",
    sizes = { { cols = 1280, rows = 800 } },
    steps = {
        { wait = { name = "Pause" }, timeout = 30000, note = "the window is there and plays" },
        { exit = 1, timeout = 30000, note = "4 s after the start the device is destroyed, the window closes, the exit code is 1" },
    },
    judge = {
        "python scripts/check-device-loss-log.py ends with ok: the last lines of takt-player.log in the folder for temporary files say: the GPU device was lost, with a reason (destroyed, or while a picture was drawn); and no line of this run says panic",
    },
}
