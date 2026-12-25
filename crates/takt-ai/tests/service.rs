// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Takt's side of an AI service against real processes: the service without a model, and the
//! probe that hangs, dies, lies and floods on demand. No model and no network anywhere.

use std::time::{Duration, Instant};

use takt_ai::proto::JobKind;
use takt_ai::{AiError, AiService, Finished, Options, State};
use takt_core::Timestamp;
use takt_core::ai::{AiResult, Span};
use takt_ipc::{IpcError, ProtocolError};

/// Long enough for a loaded machine; a test that passes never waits this long.
const PATIENCE: Duration = Duration::from_secs(30);

fn span(start_ms: i64, end_ms: i64) -> Span {
    Span::new(
        Timestamp::from_millis(start_ms),
        Timestamp::from_millis(end_ms),
    )
    .expect("a span in order")
}

/// A span no marker of the probe leaves: it counts them in seconds.
fn wide() -> Span {
    span(0, 1_000_000_000_000)
}

fn probe(mode: &str) -> Options {
    let mut options = Options::new(env!("CARGO_BIN_EXE_takt-ai-probe"));
    options.args.push(mode.into());
    options
}

fn start(mode: &str) -> AiService {
    AiService::start(&probe(mode)).expect("the probe starts")
}

/// Polls until the service is gone and returns why.
fn until_gone(service: &mut AiService) -> IpcError {
    let deadline = Instant::now() + PATIENCE;
    loop {
        match service.poll() {
            Err(AiError::Service(reason)) => return reason,
            Err(other) => panic!("another error than a lost service: {other}"),
            Ok(Some(finished)) => panic!("a job of a liar ended: {finished:?}"),
            Ok(None) => {}
        }
        assert!(Instant::now() < deadline, "the service was never ended");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Gives the probe a job and returns why the service was ended over it.
fn lie(mode: &str) -> (AiService, IpcError) {
    let mut service = start(mode);
    service
        .submit(JobKind::Markers, span(0, 1000))
        .expect("a job is taken");
    let reason = until_gone(&mut service);
    (service, reason)
}

/// After a service is gone nothing of it is used and nothing more is asked of it.
fn assert_gone(service: &mut AiService, reason: &IpcError) {
    assert_eq!(service.status().state, State::Gone(reason.to_string()));
    assert_eq!(service.poll(), Err(AiError::Service(reason.clone())));
    assert_eq!(
        service.submit(JobKind::Markers, span(0, 1)),
        Err(AiError::Service(reason.clone()))
    );
    assert_eq!(service.cancel(), Err(AiError::Service(reason.clone())));
}

#[test]
fn the_null_service_makes_a_marker_every_ten_seconds() {
    let options = Options::new(env!("CARGO_BIN_EXE_takt-ai-null"));
    let mut service = AiService::start(&options).expect("the null service starts");
    assert_eq!(service.description().name, "null");
    let status = service.status();
    assert_eq!(status.state, State::Idle);
    // The sandbox was asked for, so the service said what holds; under Windows and macOS that is all of it.
    let held = status.confinement.expect("a report of what holds");
    if cfg!(any(windows, target_os = "macos")) {
        assert!(held.is_whole(), "{held}");
    }
    assert!(status.needs.is_none());

    service
        .submit(JobKind::Markers, span(0, 35_000))
        .expect("a job is taken");
    let Some(Finished::Done(results)) = service.wait(PATIENCE).expect("the job ends") else {
        panic!("the job did not end as done");
    };
    let at: Vec<i64> = results.iter().map(|r| r.at().ticks()).collect();
    assert_eq!(at, [0, 10_000, 20_000, 30_000]);
    let AiResult::Marker(first) = &results[0] else {
        panic!("a marker");
    };
    assert_eq!(first.label(), "dummy marker 1");
    assert_eq!(service.status().state, State::Done(4));
    assert!(
        service
            .status()
            .to_string()
            .starts_with("null 1, done, 4 results, ")
    );

    // The next job gets its own number and its own results.
    service
        .submit(JobKind::Markers, span(5000, 5000))
        .expect("a job is taken");
    assert_eq!(service.wait(PATIENCE), Ok(Some(Finished::Done(Vec::new()))));
    // What it does not offer is not asked of it.
    assert_eq!(
        service.submit(JobKind::Subtitles, span(0, 1)),
        Err(AiError::NotOffered(JobKind::Subtitles))
    );
    assert_eq!(service.close(), Some(0));
}

#[test]
fn every_type_of_result_arrives_as_it_was_sent() {
    let mut service = start("all");
    service
        .submit(JobKind::Transcript, span(-1000, 10_000))
        .expect("a job is taken");
    let finished = service.wait(PATIENCE).expect("the job ends");
    assert_eq!(
        finished,
        Some(Finished::Done(takt_ai::fuzzing::sample_results()))
    );
    assert_eq!(service.close(), Some(0));
}

#[test]
fn a_job_is_given_up_and_the_service_takes_the_next() {
    let mut service = start("slow");
    service
        .submit(JobKind::Markers, wide())
        .expect("a job is taken");
    // It runs: the progress arrives, and a second job is refused meanwhile.
    let deadline = Instant::now() + PATIENCE;
    loop {
        assert_eq!(service.poll(), Ok(None));
        if let State::Running {
            progress: Some(_), ..
        } = service.status().state
        {
            break;
        }
        assert!(Instant::now() < deadline, "no progress");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        service.submit(JobKind::Markers, span(0, 1)),
        Err(AiError::Busy)
    );
    service.cancel().expect("the cancel is sent");
    assert!(matches!(
        service.status().state,
        State::Running {
            cancelling: true,
            ..
        }
    ));
    assert_eq!(service.wait(PATIENCE), Ok(Some(Finished::Cancelled)));
    assert_eq!(service.status().state, State::Cancelled);
    // A cancel without a job does nothing, and the service is still there for the next job.
    service.cancel().expect("nothing to cancel");
    service
        .submit(JobKind::Markers, wide())
        .expect("the next job is taken");
    service.cancel().expect("the cancel is sent");
    assert_eq!(service.wait(PATIENCE), Ok(Some(Finished::Cancelled)));
    assert_eq!(service.close(), Some(0));
}

#[test]
fn a_failed_job_hands_out_nothing_and_the_service_lives_on() {
    let mut service = start("fail");
    for _ in 0..2 {
        service
            .submit(JobKind::Markers, span(0, 1000))
            .expect("a job is taken");
        assert_eq!(
            service.wait(PATIENCE),
            Ok(Some(Finished::Failed {
                code: 7,
                text: "no model here".to_owned()
            }))
        );
        assert_eq!(
            service.status().state,
            State::Failed("no model here (code 7)".to_owned())
        );
    }
    assert_eq!(service.close(), Some(0));
}

#[test]
fn a_service_that_gives_up_by_itself_fails_its_job_and_is_not_taken_for_a_liar() {
    let mut service = start("quitter");
    service
        .submit(JobKind::Markers, span(0, 1000))
        .expect("a job is taken");
    assert_eq!(
        service.wait(PATIENCE),
        Ok(Some(Finished::Failed {
            code: 0,
            text: "the service gave the job up by itself".to_owned()
        }))
    );
    assert_eq!(service.close(), Some(0));
}

#[test]
fn a_service_that_reports_every_step_does_not_drown_a_slow_reader() {
    // The interface reads once per pass, and a pass can be late: here nobody reads for a while,
    // and 5000 reports of progress would be more frames than may wait unread.
    let mut service = start("chatty");
    service
        .submit(JobKind::Markers, span(0, 5_000_000))
        .expect("a job is taken");
    std::thread::sleep(Duration::from_millis(1500));
    let Some(Finished::Done(results)) = service.wait(PATIENCE).expect("the job ends") else {
        panic!("the job did not end as done");
    };
    assert_eq!(results.len(), 5000);
    assert_eq!(service.close(), Some(0));
}

#[test]
fn what_a_service_needs_is_part_of_its_status() {
    let service = start("needs");
    let line = service.status().to_string();
    assert!(line.starts_with("probe 7, idle, "), "{line}");
    assert!(line.ends_with(", needs gpu, network"), "{line}");
}

#[test]
fn another_version_is_refused_with_both_numbers() {
    let err = AiService::start(&probe("version")).expect_err("version 2 is not spoken here");
    assert_eq!(
        err,
        AiError::Service(IpcError::Protocol(ProtocolError::Version {
            theirs: 2,
            ours: 1
        }))
    );
}

#[test]
fn a_program_that_is_not_there_is_an_error_and_no_panic() {
    let options = Options::new("no-such-ai-service-of-takt");
    assert!(matches!(
        AiService::start(&options),
        Err(AiError::Service(IpcError::Spawn(_)))
    ));
}

#[test]
fn a_service_that_never_describes_itself_is_ended() {
    let mut options = probe("mute");
    options.describe_timeout = Duration::from_millis(300);
    assert!(matches!(
        AiService::start(&options),
        Err(AiError::Service(IpcError::Timeout(_)))
    ));
}

#[test]
fn a_need_nobody_knows_is_refused() {
    assert_eq!(
        AiService::start(&probe("greedy")).err(),
        Some(AiError::Service(IpcError::Protocol(
            ProtocolError::Invalid("needs")
        )))
    );
}

#[test]
fn a_service_that_hangs_is_ended_and_its_results_are_thrown_away() {
    let mut options = probe("hang");
    options.limits.heartbeat = Duration::from_millis(400);
    let mut service = AiService::start(&options).expect("the probe starts");
    service
        .submit(JobKind::Markers, span(0, 1000))
        .expect("a job is taken");
    let reason = until_gone(&mut service);
    assert!(matches!(reason, IpcError::Timeout(_)), "{reason}");
    assert_gone(&mut service, &reason);
}

#[test]
fn a_service_that_dies_ends_its_job_with_the_reason() {
    let (mut service, reason) = lie("die");
    let IpcError::Exited { code, stderr } = &reason else {
        panic!("another reason than its exit: {reason}");
    };
    assert_eq!(*code, Some(9));
    assert!(stderr.contains("out of luck"), "{stderr}");
    assert_gone(&mut service, &reason);
}

#[test]
fn a_job_that_takes_too_long_ends_the_service() {
    let mut options = probe("slow");
    options.job_timeout = Duration::from_millis(300);
    let mut service = AiService::start(&options).expect("the probe starts");
    service
        .submit(JobKind::Markers, wide())
        .expect("a job is taken");
    let reason = until_gone(&mut service);
    assert_eq!(reason, IpcError::Timeout("end of the job"));
    assert_gone(&mut service, &reason);
}

#[test]
fn a_job_with_too_many_results_ends_the_service() {
    let mut options = probe("flood");
    options.max_results = 100;
    let mut service = AiService::start(&options).expect("the probe starts");
    service
        .submit(JobKind::Markers, wide())
        .expect("a job is taken");
    let reason = until_gone(&mut service);
    assert_eq!(reason, IpcError::Limit("results of one job"));
    assert_gone(&mut service, &reason);
}

#[test]
fn a_job_whose_results_weigh_too_much_ends_the_service() {
    // What a job found is held until its end, and a mask may have megabytes: the count alone
    // would let a service fill the memory of the program.
    let mut options = probe("flood");
    options.max_result_bytes = 4096;
    let mut service = AiService::start(&options).expect("the probe starts");
    service
        .submit(JobKind::Markers, wide())
        .expect("a job is taken");
    let reason = until_gone(&mut service);
    assert_eq!(reason, IpcError::Limit("bytes of the results of one job"));
    assert_gone(&mut service, &reason);
}

#[test]
fn lies_end_the_service() {
    let cases = [
        ("miscount", "count of results"),
        ("otherjob", "record of no running job"),
        ("outside", "time outside the job"),
        ("selfcancel", "a job nobody cancelled"),
        ("garbage", "tag of a record"),
        ("ghost", "progress of no job"),
    ];
    for (mode, what) in cases {
        let (mut service, reason) = lie(mode);
        assert_eq!(
            reason,
            IpcError::Protocol(ProtocolError::Invalid(what)),
            "{mode}"
        );
        assert_gone(&mut service, &reason);
    }
}

#[test]
fn a_late_record_of_the_job_before_never_reaches_the_next_job() {
    // A record carries the number of its job. One of a job that is over is told by that number,
    // also while the next job runs: nothing of it is handed out, and the service is ended.
    let mut service = start("late");
    service
        .submit(JobKind::Markers, wide())
        .expect("a job is taken");
    let Some(Finished::Done(first)) = service.wait(PATIENCE).expect("the first job ends") else {
        panic!("the first job did not end as done");
    };
    assert_eq!(first.len(), 1);
    service
        .submit(JobKind::Markers, wide())
        .expect("the next job is taken");
    let reason = until_gone(&mut service);
    assert_eq!(
        reason,
        IpcError::Protocol(ProtocolError::Invalid("record of no running job"))
    );
    assert_gone(&mut service, &reason);
}

#[test]
fn a_result_nobody_asked_for_ends_the_service() {
    let mut service = start("stray");
    let reason = until_gone(&mut service);
    assert_eq!(
        reason,
        IpcError::Protocol(ProtocolError::Invalid("record of no running job"))
    );
    assert_gone(&mut service, &reason);
}

#[test]
fn a_fault_on_the_pipe_ends_the_service_with_its_text() {
    let (mut service, reason) = lie("fault");
    assert_eq!(
        reason,
        IpcError::Fault {
            code: 5,
            text: "the model fell over".to_owned()
        }
    );
    assert_gone(&mut service, &reason);
}
