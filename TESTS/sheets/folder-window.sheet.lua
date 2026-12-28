-- SPDX-License-Identifier: GPL-3.0-or-later
-- A folder as argument: its media files by name, and nothing else.
--   testing sheets step folder-window
-- What it replaces of the hand run "drop a folder": the command line takes the way of a drop, the drag from the
-- Explorer itself stays by hand. Needs sheet-driver of appkit with `press`, a build with libmpv and ffmpeg; silent.
-- Not part of the CI. Not yet run on a machine.
return {
    id = "takt.folder-window",
    feature = "takt.window-playlist",
    task = "takt/handabnahme-overlay-drag-drop-installer",
    title = "takt: a folder plays its media files in the order of their names",
    engine = "desktop",
    app = "takt-folder",
    sizes = { { cols = 1280, rows = 800 } },
    steps = {
        { wait = { name = "Pause" }, timeout = 30000, note = "the window is there and plays" },
        { wait = { contains = " / 0:00:30." }, timeout = 10000, note = "a.mkv (half a minute) is first by name" },
        { press = "F8", note = "F8 shows the playlist" },
        { wait = { name = "b.mkv" }, note = "the second file is there" },
        { expect = { name = "a.mkv" } },
        { expect = { name = "2 entries" }, note = "the text file of the folder is no entry" },
        { press = ">", note = ">: the next entry" },
        { wait = { contains = " / 0:01:00." }, timeout = 10000, note = "b.mkv plays" },
    },
}
