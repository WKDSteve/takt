-- SPDX-License-Identifier: GPL-3.0-or-later
-- The window playing the test file of the repository through libmpv, by the names a screen reader hears:
--   testing sheets step file-window
-- What it replaces of the hand run of the MpvBackend: the file plays and pauses in the real window, and the menus of
-- the bar list the audio and subtitle tracks (the file has one audio and two subtitle tracks); then the keys of a file:
-- j and # step through the tracks, the arrows jump, F8 shows the playlist, > and < change its entry. Needs sheet-driver
-- of appkit that knows `press` (level 2) and a build with libmpv (TAKT_LIBMPV_DIR, scripts/build-sheet-app.py); silent.
-- Not part of the CI.
return {
    id = "takt.file-window",
    feature = "takt.window-file",
    task = "takt/abnahme-runde-takt-in-der-echten-app-im-browser-und-an",
    title = "takt: a file plays in the window, with its tracks in the menus of the bar, and the keys work",
    engine = "desktop",
    app = "takt-file",
    sizes = { { cols = 1280, rows = 800 } },
    steps = {
        { wait = { name = "Pause" }, timeout = 30000, note = "the window is there and the file plays" },
        { wait = { name = "Subtitles" }, note = "the bar has the menu of the subtitle tracks (only for a file)" },
        { click = "Pause", note = "pause" },
        { expect = { name = "Play" }, note = "the button says Play" },
        { click = "Subtitles", note = "open the list of the subtitle tracks" },
        { wait = { name = "1 (deu)" }, note = "the list is open: off and the two tracks (they come a frame later)" },
        { click = "1 (deu)", note = "choose the first subtitle track" },
        { click = "Subtitles", note = "open the list again" },
        { wait = { name = "1 (deu)" }, note = "the list is open" },
        { shot = "subtitles" },
        { click = "Play", note = "play on" },
        { expect = { name = "Pause" }, note = "the button says Pause" },
        { press = "j", note = "j: the next subtitle track (the first one was chosen)" },
        { wait = { contains = "subtitles: 2 (eng)" }, note = "the bar names the second track" },
        { press = "#", note = "#: the next sound track; after the only one comes none" },
        { wait = { contains = "audio: off" }, note = "the bar says that the sound is off" },
        { click = "Pause", note = "pause: a jump of a paused file stays where it lands" },
        { press = "Home", note = "to the start" },
        { wait = { contains = "0:00:00.000 / " }, note = "the bar shows the start" },
        { press = "ArrowRight", note = "5 s forward" },
        { wait = { contains = "0:00:05.000 / " }, note = "the bar shows second 5" },
        { press = "ArrowLeft", note = "5 s back" },
        { wait = { contains = "0:00:00.000 / " }, note = "the bar shows the start again" },
        { press = "F8", note = "F8 shows the playlist" },
        { wait = { name = "second.mkv" }, note = "the playlist is there, with the second file" },
        -- Which entry plays is read from the length in the bar (a minute, half a minute): egui 0.33 does not tell a
        -- screen reader which entry of the list is the marked one.
        { expect = { contains = " / 0:01:00." }, note = "the first file is the one that plays" },
        { press = ">", note = ">: the next entry" },
        { wait = { contains = " / 0:00:30." }, timeout = 10000, note = "the second file is the one that plays" },
        { press = "<", note = "<: the entry before" },
        { wait = { contains = " / 0:01:00." }, timeout = 10000, note = "the first file again" },
        { shot = "playlist" },
    },
    judge = {
        "in the picture subtitles: the pattern of the file, the list of the subtitle tracks open (off, 1 (deu), 2 (eng)) with 1 (deu) marked, and its text in the picture",
        "in the picture playlist: the window Playlist with film.mkv and second.mkv, film.mkv marked as the one that plays",
    },
}
