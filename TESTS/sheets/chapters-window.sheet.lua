-- SPDX-License-Identifier: GPL-3.0-or-later
-- A start time and the chapters beside a film: --start=40, the menu Chapters, PageUp and PageDown.
--   testing sheets step chapters-window
-- What it replaces of the hand run "start time and chapters". The chapters of film.chapters.vtt start at 0:00, 0:20
-- and 0:40 (scripts/sheet-prepare.py chapters). Needs sheet-driver of appkit with `press`, a build with libmpv and
-- ffmpeg; silent. Not part of the CI. Not yet run on a machine.
return {
    id = "takt.chapters-window",
    feature = "takt.window-chapters",
    task = "takt/abnahme-runde-takt-in-der-echten-app-im-browser-und-an",
    title = "takt: a film starts at the time asked for, and its chapters can be chosen and stepped through",
    engine = "desktop",
    app = "takt-chapters",
    sizes = { { cols = 1280, rows = 800 } },
    steps = {
        { wait = { name = "Pause" }, timeout = 30000, note = "the window is there and plays" },
        { wait = { contains = "0:00:4" }, timeout = 5000, note = "it started at second 40, not at the beginning" },
        { click = "Pause", note = "pause: a jump of a paused file stays where it lands" },
        { press = "Home", note = "to the start" },
        { wait = { contains = "0:00:00.000 / " } },
        { press = "PageDown", note = "the next chapter" },
        { wait = { contains = "0:00:20.000 / " } },
        { press = "PageDown", note = "and the one after it" },
        { wait = { contains = "0:00:40.000 / " } },
        { press = "PageUp", note = "at the start of a chapter: the one before" },
        { wait = { contains = "0:00:20.000 / " } },
        { click = "Chapters", note = "the menu of the chapters" },
        { wait = { name = "0:40  End" } },
        { expect = { name = "0:00  Opening" } },
        { shot = "menu" },
        { click = "0:40  End", note = "a chapter of the menu" },
        { wait = { contains = "0:00:40.000 / " } },
    },
    judge = {
        "in the picture menu: the three chapters, 0:20 Middle marked, and the lines on the timeline at a third and two thirds",
    },
    manual = {
        "takt-player --start=05:12 <film with sound>: nothing of the beginning is seen or heard before the jump",
        "a second call with --reuse-window --start=01:00 plays in the same window, also when it was minimized or maximized (docs/AUFRUF.md)",
    },
}
