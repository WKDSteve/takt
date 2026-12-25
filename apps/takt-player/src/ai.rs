// SPDX-License-Identifier: GPL-3.0-or-later
//! The AI service of the player, when the person asked for one: `--ai-null` starts the service
//! without a model (`takt-ai-null`) and gives it one job for dummy markers. It is the frame of
//! the AI services tried from end to end, with its state in the diagnostic overlay (F3).
//!
//! Nothing here starts by itself: without the option no service is started, no job is given and
//! nothing is shown. The null service gets no file, no picture and no sound, only the span of
//! its job. A service that could not be started or is gone stays that way, with its reason in
//! the overlay; it is not started again behind the person's back.

use takt_ai::proto::JobKind;
use takt_ai::{AiService, Finished, Options};
use takt_core::Timestamp;
use takt_core::ai::{AiResult, Marker, Span};

/// The stretch the dummy job is about: the first minute.
const DUMMY_MILLIS: i64 = 60_000;

/// The AI service of this run and what it found.
#[derive(Debug)]
pub struct Ai {
    /// The service, unless it could not be started.
    service: Option<AiService>,
    /// Why there is no service, or why it took no job.
    refused: Option<String>,
    /// The markers of the last job that was done.
    markers: Vec<Marker>,
}

impl Ai {
    /// Starts the null service that lies with the other helper programs.
    pub fn null() -> Self {
        let name = format!(
            "{}{}",
            takt_ai::client::NULL_SERVICE,
            std::env::consts::EXE_SUFFIX
        );
        match crate::session::helper_dir_of(takt_ai::client::NULL_SERVICE) {
            Ok(dir) => Self::start(&Options::new(dir.join(name))),
            Err(why) => Self::refused(why),
        }
    }

    /// Starts the service of `options` and gives it the dummy job.
    pub fn start(options: &Options) -> Self {
        let mut service = match AiService::start(options) {
            Ok(service) => service,
            Err(why) => return Self::refused(why.to_string()),
        };
        let job = Span::new(
            Timestamp::from_millis(0),
            Timestamp::from_millis(DUMMY_MILLIS),
        )
        .map_err(|e| e.to_string())
        .and_then(|span| {
            service
                .submit(JobKind::Markers, span)
                .map_err(|e| e.to_string())
        });
        Self {
            service: Some(service),
            refused: job.err(),
            markers: Vec::new(),
        }
    }

    fn refused(why: String) -> Self {
        Self {
            service: None,
            refused: Some(why),
            markers: Vec::new(),
        }
    }

    /// Takes what the service sent since the last call. Does not wait; made for every pass of
    /// the interface.
    pub fn poll(&mut self) {
        let Some(service) = self.service.as_mut() else {
            return;
        };
        // An error is the state of the service from now on: `line` shows it.
        if let Ok(Some(Finished::Done(results))) = service.poll() {
            self.markers = results
                .into_iter()
                .filter_map(|result| match result {
                    AiResult::Marker(marker) => Some(marker),
                    _ => None,
                })
                .collect();
        }
    }

    /// The line of the overlay: the service, its version, what it is doing, what the operating
    /// system holds it to; or why there is none.
    #[must_use]
    pub fn line(&self) -> String {
        match (&self.service, &self.refused) {
            (None, why) => format!(
                "not started: {}",
                why.as_deref().unwrap_or("no reason known")
            ),
            (Some(service), Some(why)) => format!("{}, no job: {why}", service.status()),
            (Some(service), None) if self.markers.is_empty() => service.status().to_string(),
            (Some(service), None) => {
                format!("{}, {} markers kept", service.status(), self.markers.len())
            }
        }
    }
}

/// Where a test finds the helper programs of this build, if they were built.
#[cfg(test)]
fn built(name: &str) -> Option<std::path::PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .skip(1)
        .take(5)
        .map(|dir| dir.join(&file))
        .find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn a_service_that_is_not_there_says_so_in_its_line() {
        let mut ai = Ai::start(&Options::new("no-such-ai-service-of-takt"));
        ai.poll();
        let line = ai.line();
        assert!(line.starts_with("not started: AI service: "), "{line}");
        assert!(ai.markers.is_empty());
    }

    /// The null service from start to the line of the overlay. It runs where the workspace was
    /// built (`cargo test --workspace`, as the CI does); a run of this package alone has no
    /// `takt-ai-null` and says so.
    #[test]
    fn the_null_service_shows_its_state_and_hands_over_its_markers() {
        let Some(helper) = built(takt_ai::client::NULL_SERVICE) else {
            println!("n/a  takt-ai-null is not built (cargo test --workspace builds it)");
            return;
        };
        let mut ai = Ai::start(&Options::new(helper));
        let first = ai.line();
        assert!(first.starts_with("null 1, "), "{first}");
        let deadline = Instant::now() + Duration::from_secs(30);
        while ai.markers.is_empty() {
            assert!(Instant::now() < deadline, "no markers: {}", ai.line());
            ai.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        // One marker every ten seconds of the first minute.
        let at: Vec<i64> = ai.markers.iter().map(|m| m.at().ticks()).collect();
        assert_eq!(at, [0, 10_000, 20_000, 30_000, 40_000, 50_000]);
        let line = ai.line();
        assert!(line.starts_with("null 1, done, 6 results, "), "{line}");
        assert!(line.ends_with(", 6 markers kept"), "{line}");
        // What holds the process is part of the line, never left out.
        if cfg!(windows) {
            assert!(
                line.contains(", restricted_token, low_integrity, job_ui, "),
                "{line}"
            );
        }
    }
}
