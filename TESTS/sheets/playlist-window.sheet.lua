-- SPDX-License-Identifier: GPL-3.0-or-later
-- A playlist file with two films and an address: the films are the playlist, F8 names the skipped line.
--   testing sheets step playlist-window
-- What it replaces of the hand run of the MpvBackend: "drop a .m3u with two files of its folder and an http line".
-- The file is named on the command line, which takes the way of a drop. Needs sheet-driver of appkit with `press`,
-- a build with libmpv and ffmpeg; silent. Not part of the CI. Not yet run on a machine.
return {
    id = "takt.playlist-window",
    feature = "takt.window-playlist",
    task = "takt/abnahme-runde-takt-in-der-echten-app-im-browser-und-an",
    title = "takt: a playlist file plays its films, and the playlist window names the skipped line",
    engine = "desktop",
    app = "takt-playlist-file",
    sizes = { { cols = 1280, rows = 800 } },
    steps = {
        { wait = { name = "Pause" }, timeout = 30000, note = "the window is there and the first film plays" },
        { wait = { contains = " / 0:01:00." }, timeout = 10000, note = "the first entry of the list (a minute)" },
        { press = "F8", note = "F8 shows the playlist" },
        { wait = { name = "second.mkv" }, note = "the second film is in it" },
        { expect = { name = "2 entries" }, note = "the address is no entry" },
        { expect = { name = "list.m3u: 1 skipped (addresses, not files)" }, note = "and it is named" },
        { shot = "list" },
        { press = ">", note = ">: the next entry" },
        { wait = { contains = " / 0:00:30." }, timeout = 10000, note = "the second film plays" },
    },
    judge = {
        "in the picture list: the window Playlist with film.mkv and second.mkv and the line of the skipped address",
    },
}
