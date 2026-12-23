-- SPDX-License-Identifier: GPL-3.0-or-later
-- TESTS/sheets/features.lua -- the functionalities of takt as its user meets them in the window; `testing sheets report`
-- says which ones have a feature sheet (`feature = "<id>"`) and in which state. Data, read like a sheet (testing.nvim
-- docs/SHEETS.md). The rest of takt is checked by `cargo test`; these are what only the real window shows.
return {
    {
        id = "takt.window-controls",
        title = "The window plays and pauses, mutes and shows the diagnostic overlay (F3)",
        docs = "docs/KEYS.md",
    },
    {
        id = "takt.window-imported-picture",
        title = "The picture reaches the window through a texture another device wrote (the path of a hardware decoder), with the bytes of the upload",
        docs = "docs/GPU.md",
    },
    {
        id = "takt.window-file",
        title = "A file plays in the window through libmpv, with its audio and subtitle tracks in the menus of the bar",
        docs = "docs/PHASE-0.md",
    },
    {
        id = "takt.window-own-pipeline",
        title = "A file plays in the window through the own pipeline (takt-demux, takt-decode), and the bar switches to libmpv and back while it plays",
        docs = "docs/BUILD.md",
    },
    {
        id = "takt.window-device-loss",
        title = "A lost GPU device ends the window with its reason and the exit code 1, not with a panic",
        docs = "docs/GPU.md",
    },
    {
        id = "takt.window-colour",
        title = "Colour bars tagged as HDR10, HLG or PAL play through the own pipeline, and the overlay names the colour of the picture and the way takt-gpu takes it to the window",
        docs = "docs/GPU.md",
    },
    {
        id = "takt.window-broken-file",
        title = "A file that cannot play is named in the bar once, and the next entry of the playlist plays",
        docs = "docs/PHASE-0.md",
    },
}
