// SPDX-License-Identifier: Apache-2.0 OR MIT
//! AI services of Takt: helper processes that find something in a medium (subtitles, markers,
//! scene changes, a transcript, image masks) and hand it back.
//!
//! A service is a program of its own, with a runtime, a model and a license of its own, and Takt
//! talks to it the way it talks to every helper (`takt-ipc`): a pipe for control, shared memory
//! for data, a watchdog and byte limits around the process, the sandbox of the operating system
//! where there is one. This crate is what is particular to AI services:
//!
//! * [`proto`]: the versioned protocol, byte by byte (`docs/AI-PROTOCOL.md` in prose).
//! * [`serve`]: the frame a service is written in.
//! * [`client`]: Takt's side, which starts a service, gives it jobs and knows its state.
//! * [`fuzzing`]: the reading side over arbitrary bytes.
//!
//! The results themselves are types of `takt-core` ([`takt_core::ai`]).
//!
//! There is no model in here and no call to one. The one service that comes with it,
//! `takt-ai-null`, answers a job for markers with one marker every ten seconds.
//!
//! # Zone
//!
//! License zone 1 (`Apache-2.0 OR MIT`), depending on `takt-core` and `takt-ipc` only, so a
//! service under any license can link it.

#![forbid(unsafe_code)]

pub mod client;
pub mod fuzzing;
pub mod proto;
pub mod serve;

pub use client::{AiError, AiService, Finished, Options, State, Status};
