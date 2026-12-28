-- SPDX-License-Identifier: GPL-3.0-or-later
-- .testing.lua -- what the test sheets of this repository run against (testing.nvim, docs/SHEETS.md there). The sheets
-- in TESTS/sheets only name an app; how it starts is here, under testing.nvim's trust gate. takt has no Lua spec:
--   testing sheets run --all            (or: testing sheets step <id>)
-- Desktop sheets need sheet-driver of appkit ($TESTING_DESKTOP_DRIVER or on the PATH), else they are a skip. They run on
-- the private machine only (a window and a build), never on the workstation and not in the CI.

return {
    -- `testing ci`: the steps of CLAUDE.md ("Vor fertig") that run on one machine; the jobs that need FFmpeg, libmpv, a GPU
    -- or another system (ci.yml) stay with the hosted CI. `cargo test --workspace` runs without FFMPEG_DIR: the tests that
    -- need FFmpeg say SKIP and the helpers say "built without FFmpeg".
    ci = {
        default = "full",
        profiles = {
            quick = { "fmt", "control-chars", "control-chars-test", "action-pins" },
            full = { "quick", "clippy", "test", "doc", "deny" },
        },
        steps = {
            fmt = { run = { "cargo", "fmt", "--all", "--check" } },
            ["control-chars"] = { run = { "python", "scripts/check-control-chars.py" }, timeout = "2m" },
            ["control-chars-test"] = {
                run = { "python", "-m", "unittest", "discover", "-s", "scripts", "-p", "test_check_control_chars*.py" },
                timeout = "2m",
            },
            ["action-pins"] = { run = { "python", "scripts/check-action-pins.py" }, timeout = "2m" },
            clippy = {
                run = {
                    "cargo",
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--all-features",
                    "--locked",
                    "--",
                    "-D",
                    "warnings",
                },
                timeout = "40m",
            },
            test = { run = { "cargo", "test", "--workspace", "--all-features", "--locked" }, timeout = "40m" },
            doc = {
                run = { "cargo", "doc", "--workspace", "--no-deps", "--locked" },
                env = { RUSTDOCFLAGS = "-D warnings" },
                timeout = "20m",
            },
            deny = { run = { "cargo", "deny", "check", "all" }, needs = { "cargo-deny" }, timeout = "10m" },
        },
    },
    sheets = {
        apps = {
            -- The window with the test picture: the build the CI makes (no libmpv, whatever the shell sets; built by
            -- scripts/build-sheet-app.py into target/sheets-plain), the sound simulated. Without `--overlay`: the sheet
            -- shows the overlay by its key.
            ["takt-test-picture"] = {
                build = { "python", "scripts/build-sheet-app.py", "plain" },
                run = { "target/sheets-plain/debug/takt-player.exe" },
                -- `testing check-start`: the same program asked without a window (appkit-check-start/1: the GPU).
                check_start = { exe = "target/sheets-plain/debug/takt-player.exe", args = { "--check-start" } },
                env = { TAKT_AUDIO = "sim" },
                window = "Takt",
            },
            -- The same build, which destroys its own GPU device 4 s after it started (the test switch of
            -- render/loss.rs): the window has to close by itself, with the exit code 1.
            ["takt-device-loss"] = {
                build = { "python", "scripts/build-sheet-app.py", "plain" },
                run = { "target/sheets-plain/debug/takt-player.exe" },
                env = { TAKT_AUDIO = "sim", TAKT_TEST_LOSE_DEVICE_AFTER_MS = "4000" },
                window = "Takt",
            },
            -- The same build with `--imported`: the test picture reaches the GPU through a texture a D3D11 device wrote
            -- (the import path of takt-gpu, Windows on DX12), and the overlay says how it compared with the upload.
            ["takt-imported-picture"] = {
                build = { "python", "scripts/build-sheet-app.py", "plain" },
                run = { "target/sheets-plain/debug/takt-player.exe", "--overlay", "--imported" },
                env = { TAKT_AUDIO = "sim" },
                window = "Takt",
            },
            -- The window playing the test clip through libmpv: built by scripts/build-sheet-app.py into target/sheets-mpv
            -- with libmpv-2.dll beside the program (needs TAKT_LIBMPV_DIR, docs/BUILD.md). The clip is made a minute long
            -- into the folder of the run (scripts/sheet-prepare.py, needs ffmpeg): the three seconds of the file in the
            -- repository are over before a window that starts on a busy machine is paused. second.mkv, half as long, is the
            -- second entry of the playlist, for the keys > and <. Silent: mpv plays on the null device (TAKT_AUDIO=sim
            -- makes the session silent).
            ["takt-file"] = {
                build = { "python", "scripts/build-sheet-app.py", "mpv" },
                prepare = { "python", "scripts/sheet-prepare.py", "two", "${temp}" },
                run = {
                    "target/sheets-mpv/debug/takt-player.exe",
                    "--overlay",
                    "${temp}/film.mkv",
                    "${temp}/second.mkv",
                },
                env = { TAKT_AUDIO = "sim" },
                window = "Takt",
            },
            -- The window playing the test clip through the own pipeline (takt-demux and takt-decode in their helper
            -- processes), with libmpv in the same build to switch to: built by scripts/build-sheet-app.py into
            -- target/sheets-own with the three helpers, libmpv-2.dll and the FFmpeg libraries beside the program (needs
            -- TAKT_LIBMPV_DIR and FFMPEG_DIR, docs/BUILD.md). TAKT_PIPELINE=own starts with the own pipeline.
            ["takt-own-pipeline"] = {
                build = { "python", "scripts/build-sheet-app.py", "own" },
                prepare = { "python", "scripts/sheet-prepare.py", "film", "${temp}" },
                run = { "target/sheets-own/debug/takt-player.exe", "--overlay", "${temp}/film.mkv" },
                -- `testing check-start`: the GPU and, with TAKT_PIPELINE=own of this env, the three helpers beside it.
                check_start = { exe = "target/sheets-own/debug/takt-player.exe", args = { "--check-start" } },
                env = { TAKT_AUDIO = "sim", TAKT_PIPELINE = "own" },
                window = "Takt",
            },
            -- The own pipeline with colour bars tagged as HDR10, HLG and a PAL file (scripts/sheet-prepare.py): what
            -- takt-gpu does with them on the way to the window. The same build as `takt-own-pipeline`.
            ["takt-own-hdr10"] = {
                build = { "python", "scripts/build-sheet-app.py", "own" },
                prepare = { "python", "scripts/sheet-prepare.py", "hdr10", "${temp}" },
                run = { "target/sheets-own/debug/takt-player.exe", "--overlay", "${temp}/film.mkv" },
                env = { TAKT_AUDIO = "sim", TAKT_PIPELINE = "own" },
                window = "Takt",
            },
            ["takt-own-hlg"] = {
                build = { "python", "scripts/build-sheet-app.py", "own" },
                prepare = { "python", "scripts/sheet-prepare.py", "hlg", "${temp}" },
                run = { "target/sheets-own/debug/takt-player.exe", "--overlay", "${temp}/film.mkv" },
                env = { TAKT_AUDIO = "sim", TAKT_PIPELINE = "own" },
                window = "Takt",
            },
            ["takt-own-sd"] = {
                build = { "python", "scripts/build-sheet-app.py", "own" },
                prepare = { "python", "scripts/sheet-prepare.py", "sd", "${temp}" },
                run = { "target/sheets-own/debug/takt-player.exe", "--overlay", "${temp}/film.mkv" },
                env = { TAKT_AUDIO = "sim", TAKT_PIPELINE = "own" },
                window = "Takt",
            },
            -- The same build, started with a text that only has the ending of a film and then the clip: what a drop of the
            -- two did in the hand run.
            ["takt-broken-then-file"] = {
                build = { "python", "scripts/build-sheet-app.py", "mpv" },
                prepare = { "python", "scripts/sheet-prepare.py", "broken", "${temp}" },
                run = { "target/sheets-mpv/debug/takt-player.exe", "${temp}/broken.mkv", "${temp}/film.mkv" },
                env = { TAKT_AUDIO = "sim" },
                window = "Takt",
            },
            -- The same build with the clip and a film.srt beside it.
            ["takt-film-with-sidecar"] = {
                build = { "python", "scripts/build-sheet-app.py", "mpv" },
                prepare = { "python", "scripts/sheet-prepare.py", "sidecar", "${temp}" },
                run = { "target/sheets-mpv/debug/takt-player.exe", "${temp}/film.mkv" },
                env = { TAKT_AUDIO = "sim" },
                window = "Takt",
            },
            -- The test picture with TEMP in the folder of the run: the file F4 writes goes with it.
            ["takt-diagnostics"] = {
                build = { "python", "scripts/build-sheet-app.py", "plain" },
                run = { "target/sheets-plain/debug/takt-player.exe" },
                env = { TAKT_AUDIO = "sim", TEMP = "${temp}", TMP = "${temp}" },
                window = "Takt",
            },
            -- A playlist file, a folder and a film with chapters, through libmpv.
            ["takt-playlist-file"] = {
                build = { "python", "scripts/build-sheet-app.py", "mpv" },
                prepare = { "python", "scripts/sheet-prepare.py", "list", "${temp}" },
                run = { "target/sheets-mpv/debug/takt-player.exe", "${temp}/list.m3u" },
                env = { TAKT_AUDIO = "sim" },
                window = "Takt",
            },
            ["takt-folder"] = {
                build = { "python", "scripts/build-sheet-app.py", "mpv" },
                prepare = { "python", "scripts/sheet-prepare.py", "folder", "${temp}" },
                run = { "target/sheets-mpv/debug/takt-player.exe", "${temp}/media" },
                env = { TAKT_AUDIO = "sim" },
                window = "Takt",
            },
            ["takt-chapters"] = {
                build = { "python", "scripts/build-sheet-app.py", "mpv" },
                prepare = { "python", "scripts/sheet-prepare.py", "chapters", "${temp}" },
                run = { "target/sheets-mpv/debug/takt-player.exe", "--start=40", "${temp}/film.mkv" },
                env = { TAKT_AUDIO = "sim" },
                window = "Takt",
            },
            ["takt-mpv-hdr10"] = {
                build = { "python", "scripts/build-sheet-app.py", "mpv" },
                prepare = { "python", "scripts/sheet-prepare.py", "hdr10", "${temp}" },
                run = { "target/sheets-mpv/debug/takt-player.exe", "${temp}/film.mkv" },
                env = { TAKT_AUDIO = "sim" },
                window = "Takt",
            },
            -- The own pipeline with a gray clip of the tests, then a film it can show.
            ["takt-own-gray"] = {
                build = { "python", "scripts/build-sheet-app.py", "own" },
                prepare = { "python", "scripts/sheet-prepare.py", "film", "${temp}" },
                run = { "target/sheets-own/debug/takt-player.exe", "apps/takt-player/tests/data/decode-hevc-gray.mp4", "${temp}/film.mkv" },
                env = { TAKT_AUDIO = "sim", TAKT_PIPELINE = "own" },
                window = "Takt",
            },
            -- `--ai-null`: takt-ai-null is built beside the player.
            ["takt-ai-null"] = {
                build = { "python", "scripts/build-sheet-app.py", "ai" },
                run = { "target/sheets-plain/debug/takt-player.exe", "--ai-null", "--overlay" },
                env = { TAKT_AUDIO = "sim" },
                window = "Takt",
            },
        },
    },
}
