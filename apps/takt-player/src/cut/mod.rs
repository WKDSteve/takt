// SPDX-License-Identifier: GPL-3.0-or-later
//! Cutting a recording to size without encoding its picture again: marks and where they slide to
//! ([`plan`]), ffmpeg as a child process ([`proc`]), and the export ([`export`]). The window to it
//! is `ui::cut`; what a user has to know stands in `docs/SCHNITT.md`.

pub mod export;
pub mod plan;
pub mod proc;
