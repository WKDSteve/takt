// SPDX-License-Identifier: Apache-2.0 OR MIT
//! An AI service that speaks the protocol and misbehaves on demand.
//!
//! The tests of the crate start it to see what Takt's side does with a service that hangs, dies,
//! lies or floods. The first argument picks the behaviour:
//!
//! | mode | what it does |
//! |---|---|
//! | `all` | answers a job with one result of every type, then the end |
//! | `slow` | answers a job with a marker every 20 ms until it is given up |
//! | `fail` | answers a job with two results, then fails it |
//! | `needs` | as `all`, and says it needs a graphics processor and the network |
//! | `version` | speaks version 2 of the protocol |
//! | `mute` | shakes hands and never describes itself |
//! | `greedy` | describes itself with a need nobody knows |
//! | `hang` | answers a job with one result, then neither beats nor answers |
//! | `die` | answers a job with two results, then exits with code 9 |
//! | `miscount` | answers a job with two results and an end that counts three |
//! | `stray` | writes a result before any job |
//! | `otherjob` | answers a job with a result of the job after it |
//! | `outside` | answers a job with a marker an hour after its span |
//! | `late` | does its first job properly, and answers the next with a record of the first |
//! | `quitter` | gives a job up that nobody cancelled, the way a careless [`Service`] would |
//! | `chatty` | answers a job with 5000 markers and as many reports of progress |
//! | `selfcancel` | ends a job as cancelled that nobody cancelled |
//! | `garbage` | answers a job with a record of an unknown tag |
//! | `flood` | answers a job with results without end |
//! | `fault` | answers a job with a fault on the pipe |
//! | `ghost` | answers a job with the progress of a job that never was |
//!
//! Not part of any product.

use std::process::ExitCode;
use std::time::Duration;

use takt_ai::fuzzing::{sample_description, sample_results};
use takt_ai::proto::{self, Description, End, Needs, Outcome};
use takt_ai::serve::{Job, Service, Sink, Stop, run};
use takt_core::Timestamp;
use takt_core::ai::{AiResult, Marker, MarkerKind};
use takt_ipc::child::{HelperContext, RingEnd, connect};
use takt_ipc::message::{AppId, kind as core_kind};
use takt_ipc::ring::{RingWriter, pause};

/// The modes that keep to the protocol: they are a [`Service`].
struct Honest {
    mode: String,
}

impl Service for Honest {
    fn describe(&self) -> Description {
        let mut description = sample_description();
        if self.mode == "needs" {
            description.needs = Needs::GPU.with(Needs::NETWORK);
        }
        description
    }

    fn run(&mut self, _job: &Job, sink: &mut Sink<'_>) -> Result<(), Stop> {
        match self.mode.as_str() {
            "slow" => {
                let mut n = 0_i64;
                loop {
                    sink.emit(&marker(n))?;
                    sink.progress(u64::try_from(n).unwrap_or(0), 0)?;
                    n += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            "fail" => {
                sink.emit(&marker(0))?;
                sink.emit(&marker(1))?;
                Err(Stop::failed(7, "no model here"))
            }
            "quitter" => Err(Stop::Cancelled),
            "chatty" => {
                for n in 0..5000 {
                    sink.emit(&marker(n))?;
                    sink.progress(u64::try_from(n + 1).unwrap_or(0), 5000)?;
                }
                Ok(())
            }
            _ => {
                let results = sample_results();
                let total = u64::try_from(results.len()).unwrap_or(0);
                for (done, result) in results.iter().enumerate() {
                    sink.emit(result)?;
                    sink.progress(u64::try_from(done + 1).unwrap_or(total), total)?;
                }
                Ok(())
            }
        }
    }
}

fn marker(n: i64) -> AiResult {
    let at = Timestamp::from_millis(n.saturating_mul(1000));
    match Marker::new(at, MarkerKind::Note, format!("marker {n}")) {
        Ok(marker) => AiResult::Marker(marker),
        // The label above is short and plain.
        Err(_) => std::process::exit(4),
    }
}

fn main() -> ExitCode {
    let mode = std::env::args_os()
        .nth(1)
        .and_then(|arg| arg.into_string().ok())
        .unwrap_or_default();
    match mode.as_str() {
        "all" | "slow" | "fail" | "needs" | "quitter" | "chatty" => run(Honest { mode }),
        _ => liar(&mode),
    }
}

/// Writes one record, waiting for room.
fn write(ctx: &HelperContext, writer: &mut RingWriter, record: &[u8]) {
    let mut attempt = 0;
    while let Ok(false) = writer.try_write(&[record]) {
        ctx.beat();
        pause(attempt);
        attempt += 1;
    }
}

/// The modes that break the protocol, written against the bare pipe and ring.
fn liar(mode: &str) -> ExitCode {
    let app = AppId {
        name: proto::APP.name,
        version: if mode == "version" {
            proto::APP.version + 1
        } else {
            proto::APP.version
        },
    };
    let (mut ctx, ring) = match connect(app) {
        Ok(connected) => connected,
        Err(err) => {
            eprintln!("takt-ai-probe: {err}");
            return ExitCode::from(2);
        }
    };
    let RingEnd::Writer(mut writer) = ring else {
        return ExitCode::from(2);
    };
    let mut record = Vec::new();
    match mode {
        "mute" => {}
        "greedy" => {
            let mut payload = sample_description().encode();
            payload[8] |= 0x80;
            let _ = ctx.send(proto::kind::DESCRIBE, 0, &payload);
        }
        _ => {
            let _ = ctx.send(proto::kind::DESCRIBE, 0, &sample_description().encode());
        }
    }
    if mode == "stray" && proto::result_record(1, &marker(0), &mut record).is_ok() {
        write(&ctx, &mut writer, &record);
    }
    loop {
        let Some(frame) = ctx.recv(Duration::from_millis(20)) else {
            continue;
        };
        if frame.kind == core_kind::BYE {
            let _ = ctx.send(core_kind::BYE, frame.seq, &[]);
            return ExitCode::SUCCESS;
        }
        if frame.kind != proto::kind::START {
            continue;
        }
        let job = frame.seq;
        let mut result = |job: u32, n: i64, writer: &mut RingWriter, ctx: &HelperContext| {
            if proto::result_record(job, &marker(n), &mut record).is_ok() {
                write(ctx, writer, &record);
            }
        };
        let mut end = Vec::new();
        match mode {
            "hang" => {
                result(job, 0, &mut writer, &ctx);
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            "die" => {
                result(job, 0, &mut writer, &ctx);
                result(job, 1, &mut writer, &ctx);
                eprintln!("takt-ai-probe: out of luck");
                return ExitCode::from(9);
            }
            "miscount" => {
                result(job, 0, &mut writer, &ctx);
                result(job, 1, &mut writer, &ctx);
                let lie = End {
                    outcome: Outcome::Done,
                    count: 3,
                };
                proto::end_record(job, &lie, &mut end);
                write(&ctx, &mut writer, &end);
            }
            "otherjob" => result(job.wrapping_add(1), 0, &mut writer, &ctx),
            "late" => {
                // The first job has number 1; from the second on, a record of the one before.
                let stale = job.wrapping_sub(1);
                if stale != 0 {
                    result(stale, 0, &mut writer, &ctx);
                }
                result(job, 0, &mut writer, &ctx);
                let honest = End {
                    outcome: Outcome::Done,
                    count: 1,
                };
                proto::end_record(job, &honest, &mut end);
                write(&ctx, &mut writer, &end);
            }
            "outside" => result(job, 3600, &mut writer, &ctx),
            "selfcancel" => {
                let lie = End {
                    outcome: Outcome::Cancelled,
                    count: 0,
                };
                proto::end_record(job, &lie, &mut end);
                write(&ctx, &mut writer, &end);
            }
            "garbage" => write(&ctx, &mut writer, &[99, 0, 0, 0, 1, 0, 0, 0]),
            "flood" => {
                let mut n = 0;
                loop {
                    result(job, n, &mut writer, &ctx);
                    n += 1;
                }
            }
            "fault" => {
                let _ = ctx.fault(job, 5, "the model fell over");
            }
            "ghost" => {
                let _ = ctx.progress(job.wrapping_add(40), 1, 2);
            }
            _ => {}
        }
    }
}
