// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The frame a service is written in: everything of the protocol that is the same for every
//! service, so that a service is its [`Service`] and one call of [`run`].
//!
//! [`run`] connects to Takt, describes the service, waits for jobs and hands each to the
//! service with a [`Sink`] for its results. The sink writes the records, shows the heartbeat and
//! listens for the cancel, so a service that emits now and then needs to know nothing of rings
//! and pipes. A service that thinks for long between two results calls [`Sink::alive`].

use std::process::ExitCode;
use std::time::{Duration, Instant};

use takt_core::ai::{AiResult, Span};
use takt_ipc::child::{EXIT_PROTOCOL, HelperContext, RingEnd, connect};
use takt_ipc::message::kind as core_kind;
use takt_ipc::ring::{RingWriter, pause};

use crate::proto::{self, Description, End, JobKind, Outcome, Start};

/// How long [`run`] waits for a frame before it shows its heartbeat again.
const IDLE: Duration = Duration::from_millis(20);

/// The shortest time between two frames of progress. Takt ends a service whose frames pile up
/// unread, and it reads once per pass of its interface.
const PROGRESS_APART: Duration = Duration::from_millis(100);

/// One job, as the service sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Job {
    /// What is asked for.
    pub kind: JobKind,
    /// The stretch of the medium it is about.
    pub span: Span,
}

/// Why a job stops before the service is done with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// Takt gave the job up.
    Cancelled,
    /// Takt said goodbye or is gone: the process is about to end.
    Leaving,
    /// The service could not do the job. Takt shows the text.
    Failed {
        /// A number of the service's own counting.
        code: u32,
        /// Why.
        text: String,
    },
}

impl Stop {
    /// A failure with this code and text.
    #[must_use]
    pub fn failed(code: u32, text: impl Into<String>) -> Self {
        Self::Failed {
            code,
            text: text.into(),
        }
    }
}

/// A service: what it is, and what it does with a job.
pub trait Service {
    /// Who the service is. Asked once, before the first job.
    fn describe(&self) -> Description;

    /// Does one job: every result goes to `sink`, in the order it is found.
    ///
    /// # Errors
    /// What [`Sink::emit`], [`Sink::progress`] and [`Sink::alive`] return is passed on as it is
    /// (`?`); the service's own reason not to finish is [`Stop::Failed`].
    fn run(&mut self, job: &Job, sink: &mut Sink<'_>) -> Result<(), Stop>;
}

/// Where the results of a job go.
#[derive(Debug)]
pub struct Sink<'a> {
    ctx: &'a mut HelperContext,
    writer: &'a mut RingWriter,
    scratch: &'a mut Vec<u8>,
    job: u32,
    count: u64,
    stopped: Option<Stop>,
    /// When the last progress went out.
    said: Option<Instant>,
}

impl Sink<'_> {
    /// Hands one result to Takt. Waits while the ring is full, which is while Takt has not read.
    ///
    /// # Errors
    /// [`Stop::Cancelled`] or [`Stop::Leaving`] when Takt said so in the meantime, and
    /// [`Stop::Failed`] for a result the protocol cannot carry (a time base beyond its bounds, a
    /// mask above the record limit).
    pub fn emit(&mut self, result: &AiResult) -> Result<(), Stop> {
        self.alive()?;
        proto::result_record(self.job, result, self.scratch)
            .map_err(|e| Stop::failed(0, e.to_string()))?;
        self.write()?;
        self.count += 1;
        Ok(())
    }

    /// Says how far the job is. `total` is 0 while that is not known. Call it as often as is
    /// convenient: at most ten a second go out, the others are dropped.
    ///
    /// # Errors
    /// As [`alive`](Self::alive).
    pub fn progress(&mut self, done: u64, total: u64) -> Result<(), Stop> {
        self.alive()?;
        let now = Instant::now();
        if self
            .said
            .is_some_and(|said| now.saturating_duration_since(said) < PROGRESS_APART)
        {
            return Ok(());
        }
        self.said = Some(now);
        // The protocol refuses a progress beyond its total.
        let done = if total == 0 { done } else { done.min(total) };
        self.ctx
            .progress(self.job, done, total)
            .map_err(|_| Stop::Leaving)
    }

    /// Shows the heartbeat and looks whether Takt gave the job up. A service calls it in long
    /// work between two results, often enough for the watchdog (several times a second).
    ///
    /// # Errors
    /// [`Stop::Cancelled`] or [`Stop::Leaving`].
    pub fn alive(&mut self) -> Result<(), Stop> {
        if let Some(stop) = &self.stopped {
            return Err(stop.clone());
        }
        self.ctx.beat();
        while let Some(frame) = self.ctx.recv(Duration::ZERO) {
            let stop = match frame.kind {
                core_kind::CANCEL if frame.seq == self.job => Stop::Cancelled,
                // A cancel of a job that is over already crossed its end on the way.
                core_kind::CANCEL => continue,
                core_kind::BYE => {
                    let _ = self.ctx.send(core_kind::BYE, frame.seq, &[]);
                    Stop::Leaving
                }
                // One job at a time, and nothing else is said to a service that works.
                _ => {
                    let _ = self.ctx.fault(frame.seq, 0, "a job is running");
                    Stop::Leaving
                }
            };
            self.stopped = Some(stop.clone());
            return Err(stop);
        }
        Ok(())
    }

    /// Writes the record in the scratch buffer, waiting for room.
    fn write(&mut self) -> Result<(), Stop> {
        let mut attempt = 0;
        loop {
            match self.writer.try_write(&[self.scratch.as_slice()]) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(err) => return Err(Stop::failed(0, err.to_string())),
            }
            self.alive()?;
            pause(attempt);
            attempt = attempt.saturating_add(1);
        }
    }
}

/// Runs `service` as a helper process of Takt until Takt says goodbye. Call it first thing in
/// `main` and return what it returns; nothing else may write to stdout, which is the pipe.
pub fn run(mut service: impl Service) -> ExitCode {
    let (mut ctx, ring) = match connect(proto::APP) {
        Ok(connected) => connected,
        Err(err) => {
            eprintln!("not started by Takt: {err}");
            return ExitCode::from(2);
        }
    };
    let RingEnd::Writer(mut writer) = ring else {
        eprintln!("started with a ring to read: an AI service writes its results");
        return ExitCode::from(2);
    };
    if ctx
        .send(proto::kind::DESCRIBE, 0, &service.describe().encode())
        .is_err()
    {
        return ExitCode::from(3);
    }
    let mut scratch = Vec::new();
    loop {
        let Some(frame) = ctx.recv(IDLE) else {
            continue;
        };
        match frame.kind {
            core_kind::BYE => {
                let _ = ctx.send(core_kind::BYE, frame.seq, &[]);
                return ExitCode::SUCCESS;
            }
            // The job it meant is over.
            core_kind::CANCEL => {}
            proto::kind::START => {
                let Ok(start) = Start::parse(&frame.payload) else {
                    let _ = ctx.fault(frame.seq, 0, "a job that is not the protocol");
                    return ExitCode::from(u8::try_from(EXIT_PROTOCOL).unwrap_or(1));
                };
                let job = Job {
                    kind: start.kind,
                    span: start.span,
                };
                let mut sink = Sink {
                    ctx: &mut ctx,
                    writer: &mut writer,
                    scratch: &mut scratch,
                    job: frame.seq,
                    count: 0,
                    stopped: None,
                    said: None,
                };
                let outcome = match service.run(&job, &mut sink) {
                    Ok(()) => Outcome::Done,
                    Err(Stop::Cancelled) if sink.stopped == Some(Stop::Cancelled) => {
                        Outcome::Cancelled
                    }
                    // Only Takt gives a job up, and Takt ends a service that says otherwise.
                    Err(Stop::Cancelled) => Outcome::Failed {
                        code: 0,
                        text: "the service gave the job up by itself".to_owned(),
                    },
                    Err(Stop::Leaving) => return ExitCode::SUCCESS,
                    Err(Stop::Failed { code, text }) => Outcome::Failed { code, text },
                };
                let end = End {
                    outcome,
                    count: sink.count,
                };
                // From here on a cancel has nothing left to stop: the end is written whatever
                // Takt says, unless it leaves.
                sink.stopped = None;
                proto::end_record(frame.seq, &end, sink.scratch);
                let mut attempt = 0;
                loop {
                    match sink.writer.try_write(&[sink.scratch.as_slice()]) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(_) => return ExitCode::from(3),
                    }
                    if sink.alive() == Err(Stop::Leaving) {
                        return ExitCode::SUCCESS;
                    }
                    sink.stopped = None;
                    pause(attempt);
                    attempt = attempt.saturating_add(1);
                }
            }
            _ => {
                let _ = ctx.fault(frame.seq, 0, "a frame this service does not know");
                return ExitCode::from(u8::try_from(EXIT_PROTOCOL).unwrap_or(1));
            }
        }
    }
}
