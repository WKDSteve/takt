// SPDX-License-Identifier: GPL-3.0-or-later
//! Everything the main program reads from an AI service, over arbitrary bytes: the frames of the control pipe
//! with the description, the job, the progress and the fault, and the records of the results. The harness
//! itself is `takt_ai::fuzzing`, where the ordinary tests run it too.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| takt_ai::fuzzing::read_untrusted_gone(data));
