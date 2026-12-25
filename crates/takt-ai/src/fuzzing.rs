// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The reading side of the protocol as one function over arbitrary bytes: what the fuzz target
//! (`fuzz/fuzz_targets/ai_reader.rs`) runs.
//!
//! It lives here and not in the fuzz crate so that it is compiled, linted and run by the ordinary
//! tests (with the inputs of [`seeds`]) on every platform; the fuzz target is one call. Everything
//! Takt does with bytes of an AI service goes through it: the frames of the pipe and the messages
//! in them, and the records of the results. The ring those records travel in is the one of
//! `takt-ipc`, whose counters and record heads the harness of `takt-demux` covers.
//!
//! A panic in here is a finding. Besides "does not panic" it checks what the parsers promise:
//! nothing beyond the bounds comes out, and what was accepted survives being sent again.

use takt_core::ai::{
    AiResult, ImageMask, MAX_LABEL, MAX_MASK_SIDE, MAX_TEXT, Marker, MarkerKind, SceneChange, Span,
    SubtitleCue, TranscriptSegment,
};
use takt_core::{Rational, Timestamp};
use takt_ipc::frame::{FrameDecoder, encode};
use takt_ipc::message::{Fault, MAX_FAULT_TEXT, Progress, kind as core_kind};

use crate::proto::{
    self, Description, End, JobKind, JobKinds, MAX_FAILURE_TEXT, MAX_NAME, Needs, Outcome, Record,
    Start, end_record, parse_record, result_record,
};

/// Largest frame the harness lets the decoder take.
const MAX_FRAME: usize = 4096;

/// Feeds `data` to the reading side. The first byte picks the entry: 0 the pipe (the next byte is
/// the size of the chunks the stream arrives in), 1 one record, 2 a description, 3 a job.
///
/// # Panics
/// When a parser breaks one of its promises: that is what a fuzzer is looking for.
pub fn read_untrusted(data: &[u8]) {
    let Some((&entry, rest)) = data.split_first() else {
        return;
    };
    match entry % 4 {
        0 => pipe(rest),
        1 => record(rest),
        2 => description(rest),
        _ => start(rest),
    }
}

fn pipe(data: &[u8]) {
    let Some((&chunk, stream)) = data.split_first() else {
        return;
    };
    let chunk = usize::from(chunk).max(1);
    let mut decoder = FrameDecoder::new(MAX_FRAME);
    for part in stream.chunks(chunk) {
        decoder.push(part);
        loop {
            match decoder.next() {
                Ok(Some(frame)) => {
                    assert!(frame.payload.len() <= MAX_FRAME, "a frame above the limit");
                    message(frame.kind, &frame.payload);
                }
                Ok(None) => break,
                // The owner ends the service here; nothing is read after a refusal.
                Err(_) => return,
            }
        }
    }
}

fn message(kind: u16, payload: &[u8]) {
    match kind {
        proto::kind::DESCRIBE => description(payload),
        proto::kind::START => start(payload),
        core_kind::PROGRESS => {
            if let Ok(progress) = Progress::parse(payload) {
                assert!(progress.total == 0 || progress.done <= progress.total);
            }
        }
        core_kind::FAULT => {
            if let Ok(fault) = Fault::parse(payload) {
                assert!(fault.text.len() <= MAX_FAULT_TEXT);
                assert!(!fault.text.chars().any(char::is_control));
            }
        }
        _ => {}
    }
}

fn description(payload: &[u8]) {
    let Ok(description) = Description::parse(payload) else {
        return;
    };
    assert!(!description.name.is_empty() && description.name.len() <= MAX_NAME);
    assert!(
        description
            .name
            .bytes()
            .all(|b| b == b' ' || b.is_ascii_graphic()),
        "a name that is shown as it is"
    );
    assert_eq!(
        Description::parse(&description.encode()),
        Ok(description),
        "a description does not survive being sent again"
    );
}

fn start(payload: &[u8]) {
    let Ok(start) = Start::parse(payload) else {
        return;
    };
    assert!(start.span.start() <= start.span.end());
    let again = start.encode();
    assert_eq!(
        again.as_deref().map(Start::parse),
        Ok(Ok(start)),
        "a job does not survive being sent again"
    );
}

fn record(bytes: &[u8]) {
    let Ok((job, record)) = parse_record(bytes) else {
        return;
    };
    let mut again = Vec::new();
    match &record {
        Record::Result(result) => {
            bounds(result);
            assert_eq!(
                result_record(job, result, &mut again),
                Ok(()),
                "a result that came in cannot go out"
            );
        }
        Record::End(end) => {
            if let Outcome::Failed { text, .. } = &end.outcome {
                assert!(text.len() <= MAX_FAILURE_TEXT);
                assert!(!text.chars().any(char::is_control));
            }
            end_record(job, end, &mut again);
        }
    }
    assert_eq!(
        parse_record(&again),
        Ok((job, record)),
        "a record does not survive being sent again"
    );
}

/// What the types of `takt-core` promise about a result.
fn bounds(result: &AiResult) {
    let clean = |text: &str, max: usize, lines: bool| {
        assert!(!text.is_empty() && text.len() <= max);
        assert!(
            !text
                .chars()
                .any(|c| c.is_control() && !(lines && c == '\n')),
            "a control character in a text"
        );
    };
    match result {
        AiResult::Subtitle(cue) => {
            assert!(cue.span().start() <= cue.span().end());
            clean(cue.text(), MAX_TEXT, true);
        }
        AiResult::Marker(marker) => clean(marker.label(), MAX_LABEL, false),
        AiResult::SceneChange(change) => assert!(change.confidence() <= 1000),
        AiResult::Transcript(segment) => {
            assert!(segment.span().start() <= segment.span().end());
            clean(segment.text(), MAX_TEXT, true);
        }
        AiResult::Mask(mask) => {
            assert!((1..=MAX_MASK_SIDE).contains(&mask.width()));
            assert!((1..=MAX_MASK_SIDE).contains(&mask.height()));
            let len = u64::from(mask.width()) * u64::from(mask.height());
            assert_eq!(u64::try_from(mask.data().len()).ok(), Some(len));
        }
    }
}

/// One result of every type, well-formed: what the tests and the probe send.
#[must_use]
pub fn sample_results() -> Vec<AiResult> {
    let ms = Timestamp::from_millis;
    let span = |start, end| Span::new(ms(start), ms(end)).ok();
    let film = Rational::new(1001, 24_000).map(|base| Timestamp::new(48, base));
    let all = [
        span(1000, 2500)
            .and_then(|s| SubtitleCue::new(s, "first line").ok())
            .map(AiResult::Subtitle),
        film.and_then(|at| Marker::new(at, MarkerKind::Chapter, "chapter 2").ok())
            .map(AiResult::Marker),
        SceneChange::new(ms(-40), 870)
            .ok()
            .map(AiResult::SceneChange),
        span(0, 900)
            .and_then(|s| TranscriptSegment::new(s, Some(0), "hello").ok())
            .map(AiResult::Transcript),
        span(900, 900)
            .and_then(|s| TranscriptSegment::new(s, None, "nobody").ok())
            .map(AiResult::Transcript),
        ImageMask::new(ms(40), 3, 2, vec![0, 64, 128, 192, 255, 1])
            .ok()
            .map(AiResult::Mask),
    ];
    all.into_iter().flatten().collect()
}

/// A well-formed description, as the probe sends it.
#[must_use]
pub fn sample_description() -> Description {
    let mut offers = JobKinds::NONE;
    for kind in JobKind::ALL {
        offers = offers.with(kind);
    }
    Description {
        name: "probe".to_owned(),
        version: 7,
        offers,
        needs: Needs::NONE,
    }
}

/// Well-formed inputs for [`read_untrusted`], one per entry and message: where a fuzzer starts.
#[must_use]
pub fn seeds() -> Vec<(&'static str, Vec<u8>)> {
    let mut seeds = Vec::new();
    let description = sample_description().encode();
    let job = Span::new(Timestamp::from_millis(0), Timestamp::from_millis(60_000))
        .ok()
        .and_then(|span| {
            Start {
                kind: JobKind::Markers,
                span,
            }
            .encode()
            .ok()
        })
        .unwrap_or_default();

    // The pipe: a session's worth of frames, arriving in chunks of seven bytes.
    let mut stream = vec![0, 7];
    let frames: [(u16, u32, Vec<u8>); 4] = [
        (proto::kind::DESCRIBE, 0, description.clone()),
        (proto::kind::START, 1, job.clone()),
        (
            core_kind::PROGRESS,
            1,
            Progress { done: 2, total: 6 }.encode(),
        ),
        (
            core_kind::FAULT,
            1,
            Fault {
                code: 3,
                text: "no model".to_owned(),
            }
            .encode(),
        ),
    ];
    for (kind, seq, payload) in &frames {
        // The payloads above are far below the limit.
        let _ = encode(*kind, *seq, payload, MAX_FRAME, &mut stream);
    }
    seeds.push(("pipe", stream));

    let names = [
        "subtitle",
        "marker",
        "scene change",
        "transcript with a speaker",
        "transcript without one",
        "mask",
    ];
    let mut record = Vec::new();
    for (name, result) in names.into_iter().zip(sample_results()) {
        if result_record(1, &result, &mut record).is_ok() {
            let mut seed = vec![1];
            seed.extend_from_slice(&record);
            seeds.push((name, seed));
        }
    }
    let ends = [
        ("end, done", Outcome::Done),
        ("end, cancelled", Outcome::Cancelled),
        (
            "end, failed",
            Outcome::Failed {
                code: 3,
                text: "no model".to_owned(),
            },
        ),
    ];
    for (name, outcome) in ends {
        end_record(1, &End { outcome, count: 6 }, &mut record);
        let mut seed = vec![1];
        seed.extend_from_slice(&record);
        seeds.push((name, seed));
    }

    let mut seed = vec![2];
    seed.extend_from_slice(&description);
    seeds.push(("description", seed));
    let mut seed = vec![3];
    seed.extend_from_slice(&job);
    seeds.push(("job", seed));
    seeds
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_seed_is_accepted() {
        let seeds = seeds();
        // One per entry and message: a seed that was dropped while it was built would be missed.
        assert_eq!(seeds.len(), 12);
        for (name, bytes) in &seeds {
            read_untrusted(bytes);
            match bytes[0] {
                1 => assert!(parse_record(&bytes[1..]).is_ok(), "{name}"),
                2 => assert!(Description::parse(&bytes[1..]).is_ok(), "{name}"),
                3 => assert!(Start::parse(&bytes[1..]).is_ok(), "{name}"),
                _ => {}
            }
        }
    }

    #[test]
    fn a_seed_can_be_written_out_for_the_fuzzer() {
        // `TAKT_FUZZ_SEEDS_AI=<dir>` writes the corpus the fuzz run starts from (fuzz/README.md).
        let Some(dir) = std::env::var_os("TAKT_FUZZ_SEEDS_AI") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("the folder of the corpus");
        for (name, bytes) in seeds() {
            let file = name.replace([' ', ','], "-");
            std::fs::write(dir.join(file), bytes).expect("a seed");
        }
    }

    #[test]
    fn the_pipe_seed_holds_every_message() {
        let seeds = seeds();
        let stream = &seeds[0].1[2..];
        let mut decoder = FrameDecoder::new(MAX_FRAME);
        decoder.push(stream);
        let mut kinds = Vec::new();
        while let Ok(Some(frame)) = decoder.next() {
            kinds.push(frame.kind);
        }
        assert_eq!(
            kinds,
            [
                proto::kind::DESCRIBE,
                proto::kind::START,
                core_kind::PROGRESS,
                core_kind::FAULT
            ]
        );
        assert_eq!(decoder.buffered(), 0);
    }

    #[test]
    fn damaged_seeds_never_break_a_promise() {
        // Every seed cut at every length, and with every byte changed in three ways: a quick
        // stand-in for the fuzzer on machines that have none.
        for (_name, bytes) in seeds() {
            for cut in 0..bytes.len() {
                read_untrusted(&bytes[..cut]);
            }
            for at in 1..bytes.len() {
                for change in [0x01, 0x80, 0xFF] {
                    let mut damaged = bytes.clone();
                    damaged[at] ^= change;
                    read_untrusted(&damaged);
                }
            }
        }
    }

    #[test]
    fn arbitrary_bytes_never_break_a_promise() {
        // A small generator with a fixed start: the same bytes on every run.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let seeds = seeds();
        for round in 0..20_000_usize {
            let (_name, seed) = &seeds[round % seeds.len()];
            let mut bytes = seed.clone();
            let changes = 1 + next() % 4;
            for _ in 0..changes {
                let at = 1 + usize::try_from(next() % (bytes.len() as u64 - 1)).unwrap_or(0);
                bytes[at] = next().to_le_bytes()[0];
            }
            read_untrusted(&bytes);
        }
    }
}
