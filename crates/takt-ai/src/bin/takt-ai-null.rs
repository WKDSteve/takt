// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The AI service without a model: it answers a job for markers with one marker every ten
//! seconds of the span and does nothing else. It is what the frame of the AI services is tried
//! with, from the handshake to the status line of the player.

use std::process::ExitCode;

use takt_ai::proto::{Description, JobKind, JobKinds, Needs};
use takt_ai::serve::{Job, Service, Sink, Stop, run};
use takt_core::ai::{AiResult, Marker, MarkerKind};
use takt_core::{Rational, Timestamp};

/// Milliseconds between two markers.
const STEP: i64 = 10_000;
/// Markers one job has at most.
const MOST: i64 = 10_000;

struct Null;

impl Service for Null {
    fn describe(&self) -> Description {
        Description {
            name: "null".to_owned(),
            version: 1,
            offers: JobKinds::NONE.with(JobKind::Markers),
            needs: Needs::NONE,
        }
    }

    fn run(&mut self, job: &Job, sink: &mut Sink<'_>) -> Result<(), Stop> {
        if job.kind != JobKind::Markers {
            return Err(Stop::failed(1, "the null service makes markers only"));
        }
        let millis = |t: Timestamp| t.rescale(Rational::MILLIS).map(Timestamp::ticks);
        let (Some(start), Some(end)) = (millis(job.span.start()), millis(job.span.end())) else {
            return Err(Stop::failed(2, "a span beyond what milliseconds can say"));
        };
        let length = end.checked_sub(start).unwrap_or(i64::MAX);
        let count = length / STEP + i64::from(length % STEP != 0);
        if count > MOST {
            return Err(Stop::failed(3, "a span too long for dummy markers"));
        }
        let total = u64::try_from(count).unwrap_or(0);
        for (done, n) in (0..count).enumerate() {
            let at = Timestamp::from_millis(start.saturating_add(n * STEP));
            let marker = Marker::new(at, MarkerKind::Note, format!("dummy marker {}", n + 1))
                .map_err(|e| Stop::failed(4, e.to_string()))?;
            sink.emit(&AiResult::Marker(marker))?;
            sink.progress(u64::try_from(done + 1).unwrap_or(total), total)?;
        }
        Ok(())
    }
}

fn main() -> ExitCode {
    run(Null)
}
