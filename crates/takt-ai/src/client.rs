// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Takt's side of an AI service: start it, give it one job at a time, collect what it finds, and
//! know at every moment what state it is in.
//!
//! # What never happens
//!
//! * A service is never started and a job never given by this module on its own: both are calls
//!   of the program, which makes them only when the user asked for it.
//! * A job that did not end is never shown as done. The results of a job are handed out as a
//!   whole with its end ([`Finished::Done`]); when the service dies, hangs, lies or runs out of
//!   time, what it had delivered is thrown away and the state says why.
//! * A service that is gone is not started again behind the user's back.
//! * Nothing is missing silently: what the operating system holds the service to is part of the
//!   [`Status`], and so is what the service says it needs.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use takt_core::ai::{AiResult, Span};
use takt_ipc::message::{Confinement, Fault, Progress, kind as core_kind};
use takt_ipc::process::{Helper, HelperCommand, Limits};
use takt_ipc::ring::RingReader;
use takt_ipc::{IpcError, ProtocolError};

use crate::proto::{self, Description, End, JobKind, Outcome, Record, Start};

/// The file name of the service without a model, without the suffix of the system.
pub const NULL_SERVICE: &str = "takt-ai-null";

/// How a service is started and held.
#[derive(Debug, Clone)]
pub struct Options {
    /// The program of the service.
    pub helper: PathBuf,
    /// Arguments for it.
    pub args: Vec<OsString>,
    /// The bounds of the process. The sandbox is asked for unless a caller takes it out, and
    /// what really holds is in the [`Status`].
    pub limits: Limits,
    /// Bytes of the ring the results travel through, a power of two.
    pub ring_capacity: usize,
    /// How long the service has to describe itself after the handshake.
    pub describe_timeout: Duration,
    /// How long one job may take. A job that takes longer ends the service.
    pub job_timeout: Duration,
    /// How many results one job may have. A job with more ends the service.
    pub max_results: usize,
    /// How many bytes the results of one job may have together, as records. A job with more
    /// ends the service: what a job found is held in memory until its end.
    pub max_result_bytes: usize,
}

impl Options {
    /// The defaults for the service at `helper`: confined, 1 GiB of memory, no processes of its
    /// own, a ring of 8 MiB with records up to 4 MiB (a mask of 2048 x 2048), ten minutes and
    /// 65 536 results of 256 MiB together for a job.
    #[must_use]
    pub fn new(helper: impl Into<PathBuf>) -> Self {
        Self {
            helper: helper.into(),
            args: Vec::new(),
            limits: Limits {
                max_record: 4 << 20,
                memory: Some(1 << 30),
                child_processes: false,
                sandbox: true,
                ..Limits::default()
            },
            ring_capacity: 8 << 20,
            describe_timeout: Duration::from_secs(10),
            job_timeout: Duration::from_secs(600),
            max_results: 65_536,
            max_result_bytes: 256 << 20,
        }
    }

    /// The defaults for the service without a model that lies next to the running program.
    ///
    /// # Errors
    /// When the path of the running program is not known.
    pub fn null_beside_current_exe() -> std::io::Result<Self> {
        let exe = std::env::current_exe()?;
        let dir = exe.parent().unwrap_or_else(|| Path::new("."));
        Ok(Self::new(dir.join(format!(
            "{NULL_SERVICE}{}",
            std::env::consts::EXE_SUFFIX
        ))))
    }
}

/// Why a call did not do what it was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AiError {
    /// The service could not be started, is gone or was ended; the reason says which.
    Service(IpcError),
    /// A job is running: one at a time.
    Busy,
    /// The service does not do jobs of this kind.
    NotOffered(JobKind),
    /// The span of the job has a time the protocol cannot carry.
    Time,
}

impl std::fmt::Display for AiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Service(err) => write!(f, "AI service: {err}"),
            Self::Busy => f.write_str("the AI service is busy with a job"),
            Self::NotOffered(kind) => write!(f, "the AI service does no {}", kind.name()),
            Self::Time => f.write_str("a time the AI protocol cannot carry"),
        }
    }
}

impl std::error::Error for AiError {}

impl From<IpcError> for AiError {
    fn from(err: IpcError) -> Self {
        Self::Service(err)
    }
}

/// How a job ended, with what it found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finished {
    /// The job is done: all its results, in the order the service found them.
    Done(Vec<AiResult>),
    /// The job was given up. What it had found is thrown away.
    Cancelled,
    /// The service could not do the job. What it had found is thrown away.
    Failed {
        /// A number of the service's own counting.
        code: u32,
        /// Why: foreign text, bounded, control characters replaced.
        text: String,
    },
}

/// What a service is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// It waits for a job and has not had one yet.
    Idle,
    /// A job is running.
    Running {
        /// What it is about.
        kind: JobKind,
        /// How far it is, as the service last said: done and total, total 0 for "not known".
        progress: Option<(u64, u64)>,
        /// Whether it was told to give the job up and has not ended it yet.
        cancelling: bool,
    },
    /// The last job is done, with this many results.
    Done(usize),
    /// The last job was given up.
    Cancelled,
    /// The last job failed, for this reason.
    Failed(String),
    /// The service is gone or was ended, for this reason. It does no further job.
    Gone(String),
}

/// Everything there is to show about a service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// Its name, as it said it.
    pub name: String,
    /// Its version, as it said it.
    pub version: u32,
    /// What it says it needs.
    pub needs: proto::Needs,
    /// What the operating system holds it to; `None` when it was started without the sandbox.
    pub confinement: Option<Confinement>,
    /// What it is doing.
    pub state: State,
}

impl std::fmt::Display for Status {
    /// One line: `null 1, running markers 40 %, restricted_token, low_integrity, job_ui`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}, ", self.name, self.version)?;
        match &self.state {
            State::Idle => f.write_str("idle")?,
            State::Running {
                kind,
                progress,
                cancelling,
            } => {
                f.write_str(if *cancelling {
                    "cancelling "
                } else {
                    "running "
                })?;
                f.write_str(kind.name())?;
                match progress {
                    Some((done, total)) if *total > 0 => {
                        let percent = u128::from(*done) * 100 / u128::from(*total);
                        write!(f, " {percent} %")?;
                    }
                    Some((done, _)) => write!(f, " {done}")?,
                    None => {}
                }
            }
            State::Done(results) => write!(f, "done, {results} results")?,
            State::Cancelled => f.write_str("cancelled")?,
            State::Failed(why) => write!(f, "failed: {why}")?,
            State::Gone(why) => write!(f, "gone: {why}")?,
        }
        match self.confinement {
            Some(held) => write!(f, ", {held}")?,
            None => f.write_str(", sandbox not asked for")?,
        }
        if !self.needs.is_none() {
            write!(f, ", needs {}", self.needs)?;
        }
        Ok(())
    }
}

/// The job that runs.
#[derive(Debug)]
struct Running {
    job: u32,
    kind: JobKind,
    span: Span,
    deadline: Instant,
    progress: Option<(u64, u64)>,
    cancelling: bool,
    results: Vec<AiResult>,
    /// The bytes of the records of `results`.
    bytes: usize,
}

/// A running AI service.
///
/// Dropping it ends the process.
#[derive(Debug)]
pub struct AiService {
    helper: Helper,
    ring: RingReader,
    description: Description,
    job_timeout: Duration,
    max_results: usize,
    max_result_bytes: usize,
    /// The number of the last job; the next one gets the next number.
    last_job: u32,
    running: Option<Running>,
    /// How the last job ended, for the status.
    last: State,
    scratch: Vec<u8>,
    /// Set when the service is gone or was caught lying: nothing it wrote is used any more.
    failed: Option<IpcError>,
}

impl AiService {
    /// Starts the service and waits until it has described itself.
    ///
    /// # Errors
    /// [`AiError::Service`] when the program cannot be started, speaks another version of the
    /// protocol ([`ProtocolError::Version`] names both), does not describe itself in time or
    /// describes itself with something that is not the protocol.
    pub fn start(options: &Options) -> Result<Self, AiError> {
        if options.limits.max_record < proto::MIN_RECORD {
            return Err(AiError::Service(IpcError::Spawn(format!(
                "a record limit of {} bytes is below the {} an AI service needs",
                options.limits.max_record,
                proto::MIN_RECORD
            ))));
        }
        let mut command = HelperCommand::new(&options.helper, proto::APP)
            .limits(options.limits.clone())
            .ring_capacity(options.ring_capacity);
        for arg in &options.args {
            command = command.arg(arg);
        }
        let (mut helper, ring) = command.spawn_reading()?;
        let first = helper.recv(options.describe_timeout)?;
        let description = match first.kind {
            proto::kind::DESCRIBE => {
                Description::parse(&first.payload).map_err(|e| condemn(&helper, e))?
            }
            core_kind::FAULT => {
                let fault = Fault::parse(&first.payload).map_err(|e| condemn(&helper, e))?;
                return Err(AiError::Service(IpcError::Fault {
                    code: fault.code,
                    text: fault.text,
                }));
            }
            _ => {
                return Err(condemn(
                    &helper,
                    ProtocolError::Invalid("first frame of an AI service"),
                ));
            }
        };
        Ok(Self {
            helper,
            ring,
            description,
            job_timeout: options.job_timeout,
            max_results: options.max_results,
            max_result_bytes: options.max_result_bytes,
            last_job: 0,
            running: None,
            last: State::Idle,
            scratch: Vec::new(),
            failed: None,
        })
    }

    /// Who the service says it is.
    #[must_use]
    pub const fn description(&self) -> &Description {
        &self.description
    }

    /// Everything there is to show about the service, as of the last [`poll`](Self::poll).
    #[must_use]
    pub fn status(&self) -> Status {
        let state = match (&self.failed, &self.running) {
            (Some(reason), _) => State::Gone(reason.to_string()),
            (None, Some(running)) => State::Running {
                kind: running.kind,
                progress: running.progress,
                cancelling: running.cancelling,
            },
            (None, None) => self.last.clone(),
        };
        Status {
            name: self.description.name.clone(),
            version: self.description.version,
            needs: self.description.needs,
            confinement: self.helper.confinement(),
            state,
        }
    }

    /// Gives the service a job. Its results come with [`poll`](Self::poll).
    ///
    /// # Errors
    /// [`AiError::Busy`] while a job runs, [`AiError::NotOffered`] for a kind the service did not
    /// offer, [`AiError::Time`] for a span the protocol cannot carry, [`AiError::Service`] when
    /// the service is gone.
    pub fn submit(&mut self, kind: JobKind, span: Span) -> Result<(), AiError> {
        if let Some(reason) = &self.failed {
            return Err(AiError::Service(reason.clone()));
        }
        if self.running.is_some() {
            return Err(AiError::Busy);
        }
        if !self.description.offers.has(kind) {
            return Err(AiError::NotOffered(kind));
        }
        let payload = Start { kind, span }.encode().map_err(|_| AiError::Time)?;
        // 0 is the `seq` of frames that belong to no job.
        let job = self.last_job.checked_add(1).unwrap_or(1);
        if let Err(err) = self.helper.send(proto::kind::START, job, &payload) {
            return Err(self.gone(err));
        }
        self.last_job = job;
        self.running = Some(Running {
            job,
            kind,
            span,
            deadline: Instant::now() + self.job_timeout,
            progress: None,
            cancelling: false,
            results: Vec::new(),
            bytes: 0,
        });
        Ok(())
    }

    /// Tells the service to give the running job up. The job ends with [`Finished::Cancelled`],
    /// or as done when its end was on the way already. Without a running job nothing happens.
    ///
    /// # Errors
    /// [`AiError::Service`] when the service is gone.
    pub fn cancel(&mut self) -> Result<(), AiError> {
        if let Some(reason) = &self.failed {
            return Err(AiError::Service(reason.clone()));
        }
        let Some(running) = self.running.as_mut() else {
            return Ok(());
        };
        if running.cancelling {
            return Ok(());
        }
        running.cancelling = true;
        let job = running.job;
        match self.helper.send(core_kind::CANCEL, job, &[]) {
            Ok(()) => Ok(()),
            Err(err) => Err(self.gone(err)),
        }
    }

    /// Takes what the service has sent since the last call. `Ok(Some(_))` once, when the running
    /// job ended; `Ok(None)` while it runs and while there is none. Does not wait.
    ///
    /// # Errors
    /// [`AiError::Service`] when the service is gone, lied or ran out of time. The job that ran
    /// is over then, and what it had found is thrown away; every later call returns the same.
    pub fn poll(&mut self) -> Result<Option<Finished>, AiError> {
        if let Some(reason) = &self.failed {
            return Err(AiError::Service(reason.clone()));
        }
        loop {
            match self.helper.try_recv() {
                Ok(Some(frame)) => self.frame(frame.kind, frame.seq, &frame.payload)?,
                Ok(None) => break,
                Err(err) => return Err(self.gone(err)),
            }
        }
        loop {
            match self.ring.try_read(&mut self.scratch) {
                Ok(true) => {}
                Ok(false) => break,
                Err(err) => return Err(self.lied(err)),
            }
            let (job, record) = match proto::parse_record(&self.scratch) {
                Ok(parsed) => parsed,
                Err(err) => return Err(self.lied(err)),
            };
            // One job at a time, and the next one starts only after the end of the one before:
            // a record of another job, or of none, is a record nobody asked for.
            let Some(running) = self.running.as_mut().filter(|r| r.job == job) else {
                return Err(self.lied(ProtocolError::Invalid("record of no running job")));
            };
            match record {
                Record::Result(result) => {
                    // A result is about the stretch that was asked for, its end included.
                    let at = result.at();
                    if at < running.span.start() || at > running.span.end() {
                        return Err(self.lied(ProtocolError::Invalid("time outside the job")));
                    }
                    if running.results.len() >= self.max_results {
                        return Err(self.ended(IpcError::Limit("results of one job")));
                    }
                    // A record is what a result weighs: its text or its mask and little else.
                    running.bytes = running.bytes.saturating_add(self.scratch.len());
                    if running.bytes > self.max_result_bytes {
                        return Err(self.ended(IpcError::Limit("bytes of the results of one job")));
                    }
                    running.results.push(result);
                }
                Record::End(end) => return self.end(end).map(Some),
            }
        }
        if let Err(err) = self.helper.check() {
            return Err(self.gone(err));
        }
        if self
            .running
            .as_ref()
            .is_some_and(|r| Instant::now() >= r.deadline)
        {
            return Err(self.ended(IpcError::Timeout("end of the job")));
        }
        Ok(None)
    }

    /// As [`poll`](Self::poll), waiting at most `timeout` for the job to end.
    ///
    /// # Errors
    /// As [`poll`](Self::poll).
    pub fn wait(&mut self, timeout: Duration) -> Result<Option<Finished>, AiError> {
        let deadline = Instant::now() + timeout;
        let mut attempt = 0;
        loop {
            if let Some(finished) = self.poll()? {
                return Ok(Some(finished));
            }
            if self.running.is_none() || Instant::now() >= deadline {
                return Ok(None);
            }
            takt_ipc::ring::pause(attempt);
            attempt = attempt.saturating_add(1);
        }
    }

    /// The process id of the service.
    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.helper.pid()
    }

    /// Ends the service in good order and returns its exit code, if it left by itself.
    #[must_use]
    pub fn close(self) -> Option<i32> {
        self.helper.shutdown()
    }

    /// One frame of the pipe.
    fn frame(&mut self, kind: u16, seq: u32, payload: &[u8]) -> Result<(), AiError> {
        match kind {
            core_kind::PROGRESS => {
                let progress = match Progress::parse(payload) {
                    Ok(progress) => progress,
                    Err(err) => return Err(self.lied(err)),
                };
                // The pipe and the ring are two ways: the progress of a job may arrive after
                // its end. Of a job that never was it may not.
                if seq == 0 || seq > self.last_job {
                    return Err(self.lied(ProtocolError::Invalid("progress of no job")));
                }
                if let Some(running) = self.running.as_mut().filter(|r| r.job == seq) {
                    running.progress = Some((progress.done, progress.total));
                }
                Ok(())
            }
            core_kind::FAULT => {
                let fault = match Fault::parse(payload) {
                    Ok(fault) => fault,
                    Err(err) => return Err(self.lied(err)),
                };
                let reason = IpcError::Fault {
                    code: fault.code,
                    text: fault.text,
                };
                Err(self.ended(reason))
            }
            _ => Err(self.lied(ProtocolError::Invalid("frame of an AI service"))),
        }
    }

    /// The end of the running job.
    fn end(&mut self, end: End) -> Result<Finished, AiError> {
        let Some(running) = self.running.take() else {
            return Err(self.lied(ProtocolError::Invalid("end of no running job")));
        };
        if u64::try_from(running.results.len()).ok() != Some(end.count) {
            return Err(self.lied(ProtocolError::Invalid("count of results")));
        }
        let finished = match end.outcome {
            Outcome::Done => Finished::Done(running.results),
            // Nobody but Takt gives a job up.
            Outcome::Cancelled if !running.cancelling => {
                return Err(self.lied(ProtocolError::Invalid("a job nobody cancelled")));
            }
            Outcome::Cancelled => Finished::Cancelled,
            Outcome::Failed { code, text } => Finished::Failed { code, text },
        };
        self.last = match &finished {
            Finished::Done(results) => State::Done(results.len()),
            Finished::Cancelled => State::Cancelled,
            Finished::Failed { code, text } => State::Failed(format!("{text} (code {code})")),
        };
        Ok(finished)
    }

    /// The service is gone: the job that ran is over, its results are thrown away.
    fn gone(&mut self, reason: IpcError) -> AiError {
        self.running = None;
        self.failed = Some(reason.clone());
        AiError::Service(reason)
    }

    /// Takt ends the service, for this reason.
    fn ended(&mut self, reason: IpcError) -> AiError {
        self.helper.condemn(reason.clone());
        self.gone(reason)
    }

    /// The service sent something that is not the protocol: it is ended.
    fn lied(&mut self, err: ProtocolError) -> AiError {
        self.ended(IpcError::Protocol(err))
    }
}

/// Ends a service that sent something impossible before it was in use.
fn condemn(helper: &Helper, err: ProtocolError) -> AiError {
    let reason = IpcError::Protocol(err);
    helper.condemn(reason.clone());
    AiError::Service(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(state: State) -> Status {
        Status {
            name: "null".to_owned(),
            version: 1,
            needs: proto::Needs::NONE,
            confinement: Some(Confinement::NONE),
            state,
        }
    }

    #[test]
    fn the_status_is_one_line_that_says_everything() {
        assert_eq!(
            status(State::Idle).to_string(),
            "null 1, idle, not confined"
        );
        let running = |progress, cancelling| State::Running {
            kind: JobKind::Markers,
            progress,
            cancelling,
        };
        assert_eq!(
            status(running(None, false)).to_string(),
            "null 1, running markers, not confined"
        );
        assert_eq!(
            status(running(Some((2, 5)), false)).to_string(),
            "null 1, running markers 40 %, not confined"
        );
        assert_eq!(
            status(running(Some((17, 0)), true)).to_string(),
            "null 1, cancelling markers 17, not confined"
        );
        // The largest numbers a service can claim do not overflow the percentage.
        assert_eq!(
            status(running(Some((u64::MAX, u64::MAX)), false)).to_string(),
            "null 1, running markers 100 %, not confined"
        );
        assert_eq!(
            status(State::Done(6)).to_string(),
            "null 1, done, 6 results, not confined"
        );
        assert_eq!(
            status(State::Failed("no model (code 3)".to_owned())).to_string(),
            "null 1, failed: no model (code 3), not confined"
        );
        let mut open = status(State::Cancelled);
        open.confinement = None;
        open.needs = proto::Needs::GPU.with(proto::Needs::NETWORK);
        assert_eq!(
            open.to_string(),
            "null 1, cancelled, sandbox not asked for, needs gpu, network"
        );
    }
}
