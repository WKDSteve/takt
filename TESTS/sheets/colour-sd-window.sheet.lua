-- SPDX-License-Identifier: GPL-3.0-or-later
-- The window playing colour bars tagged as a PAL file (BT.601, 625 lines) through the own pipeline:
--   testing sheets step colour-sd-window
-- What it replaces of a hand run: the pipeline reads the tags of the file (takt-demux, takt-decode), takt-gpu takes the
-- picture to BT.709 SDR in the window, and the overlay names both, so the sheet checks the way by the name of that line
-- even where the capture does not show the video area (a wgpu surface it does not see). What stays for the judge: the
-- bars in the right order and colours, the grey wedge without steps and without a cast, white not burnt out. Needs
-- sheet-driver of appkit and a build with libmpv and FFmpeg (scripts/build-sheet-app.py own), ffmpeg with libx264 in
-- PATH for the clip; silent. Not part of the CI. Not yet run on a machine: the first run is the acceptance of it.
return {
    id = "takt.colour-sd-window",
    feature = "takt.window-colour",
    task = "takt/takt-gpu-sheets-hdr-und-sd-clip-im-fenster",
    title = "takt: colour bars tagged as a PAL file (BT.601, 625 lines) play through the own pipeline, the overlay names colour and path",
    engine = "desktop",
    app = "takt-own-sd",
    sizes = { { cols = 1280, rows = 800 } },
    steps = {
        { wait = { name = "Pause" }, timeout = 30000, note = "the window is there and plays" },
        { wait = { name = "Pipeline: own" }, timeout = 20000, note = "the file plays through the own pipeline" },
        { wait = { contains = "colour bt.601-625/bt.1886 limited" }, timeout = 20000, note = "the overlay names the colour of the picture and what is done to it" },
        { click = "Pause", note = "pause: the picture stays" },
        { expect = { name = "Play" }, note = "the button says Play" },
        { shot = "sd" },
    },
    judge = {
        "in the picture sd: the overlay has a line colour bt.601-625/bt.1886 limited with gamut bt.601-625 to bt.709 and no tone mapping",
        "the picture is the colour bars in the order white, yellow, cyan, green, magenta, red, blue (top), with the grey wedge and the dark strip below it (bottom), as bars of the same strength as the tags of an SDR file would give",
    },
}
