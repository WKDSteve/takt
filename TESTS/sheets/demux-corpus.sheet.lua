-- SPDX-License-Identifier: GPL-3.0-or-later
-- takt-demux against ffprobe over a folder of own films. Questions for a person only, nothing is started:
--   testing sheets step demux-corpus
-- Blocked as an automated sheet: the corpus test (TAKT_DEMUX_CORPUS, `cargo test -p takt-demux --test demux corpus`)
-- is not written yet, and the films are private files that are in no repository.
return {
    id = "takt.demux-corpus",
    task = "takt/takt-demux-echte-dateien-gegen-ffprobe",
    title = "takt-demux: own films against ffprobe",
    engine = "manual",
    manual = {
        "after the corpus test exists: run it over the own collection (at least 50 files from different sources) with FFMPEG_DIR set and ffprobe of the same version in PATH",
        "every deviation becomes a test clip or a bug task; number of files, deviations and the throughput of demux-speed go to docs/reviews/phase-1.md",
    },
}
