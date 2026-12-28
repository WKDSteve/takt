-- SPDX-License-Identifier: GPL-3.0-or-later
-- A pixel format the own pipeline cannot show: the bar names it, and the line stays when the next film begins.
--   testing sheets step gray-format-window
-- What it replaces of the hand run "further pixel formats". Needs sheet-driver of appkit with `press`, a build with
-- libmpv and FFmpeg (scripts/build-sheet-app.py own) and ffmpeg; silent. Not part of the CI. Not yet run on a machine.
return {
    id = "takt.gray-format-window",
    feature = "takt.window-own-pipeline",
    task = "takt/abnahme-runde-takt-in-der-echten-app-im-browser-und-an",
    title = "takt: a gray film is named as not supported, and the line stays over the next film",
    engine = "desktop",
    app = "takt-own-gray",
    sizes = { { cols = 1280, rows = 800 } },
    steps = {
        {
            wait = { name = "no picture: the pixel format gray is not supported yet" },
            timeout = 30000,
            note = "the bar says why there is no picture",
        },
        { press = ">", note = ">: the next film (nothing to do when it began by itself)" },
        { wait = { contains = " / 0:01:00." }, timeout = 20000, note = "the film after it plays" },
        { expect = { name = "no picture: the pixel format gray is not supported yet" }, note = "the line stays" },
        { shot = "next" },
    },
    judge = {
        "in the picture next: the pattern of the second film, not the picture of the gray one",
    },
}
