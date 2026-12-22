-- SPDX-License-Identifier: GPL-3.0-or-later
-- The window with the test picture, by the names a screen reader hears (egui through accesskit):
--   testing sheets step test-picture-window
-- What it replaces of the hand runs: play, pause and mute in the real window, by the buttons and by their keys, the
-- overlay (F3) in a picture for the judge, and Escape, which ends the player. Needs sheet-driver of appkit that knows
-- `press` (level 2), else it is a skip; not part of the CI.
return {
    id = "takt.test-picture-window",
    feature = "takt.window-controls",
    task = "takt/handabnahme-overlay-drag-drop-installer",
    title = "takt: the window with the test picture, its controls, its keys and the overlay",
    engine = "desktop",
    app = "takt-test-picture",
    sizes = { { cols = 1280, rows = 800 } },
    steps = {
        { wait = { name = "Pause" }, timeout = 20000, note = "the window is there and plays" },
        { press = "Space", note = "the space bar pauses" },
        { expect = { name = "Play" }, note = "the button says Play" },
        { press = "Space", note = "the space bar plays on" },
        { expect = { name = "Pause" }, note = "the button says Pause" },
        { press = "m", note = "m mutes" },
        { expect = { name = "Unmute" }, note = "the button says Unmute" },
        { press = "m", note = "m brings the sound back" },
        { expect = { name = "Mute" }, note = "the button says Mute" },
        -- The player starts without the overlay, so only the key can have shown it.
        { press = "F3", note = "F3 shows the overlay" },
        { wait = { contains = "Diagnostics (F3 hides" }, note = "the overlay is there" },
        { click = "Pause", note = "pause" },
        { expect = { name = "Play" }, note = "the button says Play" },
        { click = "Play", note = "play again" },
        { expect = { name = "Pause" }, note = "the button says Pause" },
        { click = "Mute", note = "mute" },
        { expect = { name = "Unmute" }, note = "the button says Unmute" },
        { click = "Unmute", note = "sound again" },
        { expect = { name = "Mute" }, note = "the button says Mute" },
        -- The volume slider is not addressed: egui names its label "Volume" too, three elements answer to it.
        { shot = "overlay" },
        -- The button that was clicked by its name has the focus: the space bar pauses and does not click it.
        { press = "Space", note = "the space bar pauses with the focus on a button" },
        { expect = { name = "Play" }, note = "the button says Play" },
        { expect = { name = "Mute" }, note = "the sound stays on" },
        { press = "Escape", note = "Escape quits" },
        { exit = 0, timeout = 10000, note = "the player ended with success" },
    },
    judge = {
        -- The picture of the test picture itself may stay black in the shot (a wgpu surface the capture does not see).
        "in the picture overlay: the overlay with the error histogram, the anchor age and the line audio saying SIMULATED",
    },
}
