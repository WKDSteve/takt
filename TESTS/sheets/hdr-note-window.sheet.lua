-- SPDX-License-Identifier: GPL-3.0-or-later
-- An HDR file through libmpv: the bar says that it is shown as SDR, the overlay names the same.
--   testing sheets step hdr-note-window
-- What it replaces of the hand run of the MpvBackend with an HDR file. The clip is colour bars tagged HDR10. Needs
-- sheet-driver of appkit with `press`, a build with libmpv and ffmpeg with libx264; silent. Not part of the CI.
-- Not yet run on a machine.
return {
    id = "takt.hdr-note-window",
    feature = "takt.window-file",
    task = "takt/abnahme-runde-takt-in-der-echten-app-im-browser-und-an",
    title = "takt: an HDR file played by libmpv is named as cut off at white",
    engine = "desktop",
    app = "takt-mpv-hdr10",
    sizes = { { cols = 1280, rows = 800 } },
    steps = {
        { wait = { name = "Pause" }, timeout = 30000, note = "the window is there and plays" },
        { wait = { contains = "HDR is shown as SDR for now" }, timeout = 20000, note = "the bar says it" },
        { press = "F3", note = "F3 shows the overlay" },
        { wait = { contains = "shown as bt.709, hdr cut off at white" }, note = "the overlay names the limit" },
        { click = "Pause", note = "pause: the picture stays" },
        { shot = "hdr" },
    },
    judge = {
        "in the picture hdr: the bars are too bright and burnt out (expected on this path), no other colour cast",
    },
}
