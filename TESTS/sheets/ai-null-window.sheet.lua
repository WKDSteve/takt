-- SPDX-License-Identifier: GPL-3.0-or-later
-- The AI service without a model: with --ai-null the overlay has a line `ai` with the result of the dummy job.
--   testing sheets step ai-null-window
-- What it replaces of the hand run "AI service without a model". Windows only (the confinement it names). Needs
-- sheet-driver of appkit; the build holds takt-ai-null beside the player. Not part of the CI. Not yet run on a machine.
return {
    id = "takt.ai-null-window",
    feature = "takt.window-ai-null",
    task = "takt/abnahme-runde-takt-in-der-echten-app-im-browser-und-an",
    title = "takt: the AI service without a model reports its job in the overlay, confined",
    engine = "desktop",
    app = "takt-ai-null",
    sizes = { { cols = 1280, rows = 800 } },
    steps = {
        { wait = { name = "Pause" }, timeout = 20000, note = "the window is there and plays" },
        { wait = { contains = "6 markers kept" }, timeout = 30000, note = "the dummy job is done" },
        {
            expect = { contains = "restricted_token, low_integrity, job_ui" },
            note = "the line names what confines the service",
        },
        { shot = "ai" },
    },
    manual = {
        "end takt-ai-null in the task manager while the player runs: the line says gone: with the reason, the player plays on, the service does not come back",
        "without --ai-null: no line ai, and no takt-ai-null in the task manager",
    },
}
