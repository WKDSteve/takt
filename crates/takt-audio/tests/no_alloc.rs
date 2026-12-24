// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Producer and consumer never allocate after `ring`: every call of the audio
//! path runs under `assert_no_alloc`, which aborts the test process on the
//! first allocation (in debug builds, which `cargo test` uses).

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use takt_audio::ring;

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

#[test]
fn push_pop_and_the_counters_do_not_allocate() {
    let (mut tx, mut rx) = ring(2, 5);
    let input = [0.25_f32; 16];
    let mut out = [0.0_f32; 16];
    assert_no_alloc(|| {
        for _ in 0..1_000 {
            // Eight frames into five: a wrap and an overflow on every round.
            tx.push(&input);
            let _ = tx.free_frames();
            let _ = rx.available_frames();
            rx.pop(&mut out[..6]);
            rx.pop(&mut out);
            let _ = tx.overflowed() + rx.overflowed();
        }
    });
    assert_eq!(tx.overflowed(), 3_000);
}

#[test]
fn the_callback_does_not_allocate_full_or_empty() {
    use std::sync::Arc;
    use takt_audio::OutputCallback;
    use takt_clock::{AudioMasterClock, ManualMonotonic, MonotonicSource};

    let time = Arc::new(ManualMonotonic::new());
    let clock = AudioMasterClock::new(
        48_000,
        Arc::clone(&time) as Arc<dyn MonotonicSource>,
        20_000_000,
    );
    let (mut tx, rx) = ring(2, 960);
    let mut callback = OutputCallback::new(
        rx,
        clock.writer().unwrap(),
        Arc::clone(&time) as Arc<dyn MonotonicSource>,
    );
    let stats = callback.stats();
    let mut out = [0.0_f32; 480 * 2];
    tx.push(&[0.5; 960 * 2]);
    // fill runs under assert_no_alloc itself; the outer guard also covers
    // the reads of the counters.
    assert_no_alloc(|| {
        for _ in 0..10 {
            time.advance(10_000_000);
            callback.fill(&mut out);
        }
        let _ = (stats.callbacks(), stats.xruns(), stats.silent_frames());
    });
    assert_eq!((stats.callbacks(), stats.xruns()), (10, 8));
}

#[test]
fn the_conversion_to_integers_does_not_allocate() {
    use std::sync::Arc;
    use takt_audio::OutputCallback;
    use takt_clock::{AudioMasterClock, ManualMonotonic, MonotonicSource};

    let time = Arc::new(ManualMonotonic::new());
    let clock = AudioMasterClock::new(
        48_000,
        Arc::clone(&time) as Arc<dyn MonotonicSource>,
        20_000_000,
    );
    let (mut tx, rx) = ring(2, 8_192);
    let mut callback = OutputCallback::new(
        rx,
        clock.writer().unwrap(),
        Arc::clone(&time) as Arc<dyn MonotonicSource>,
    );
    let stats = callback.stats();
    // Larger than the stack buffer of the conversion: converted in parts.
    let mut wide = vec![0_i16; 2_048 * 2];
    let mut deep = vec![0_i32; 480 * 2];
    tx.push(&vec![0.5_f32; 8_192 * 2]);
    assert_no_alloc(|| {
        for _ in 0..4 {
            callback.fill_as(&mut wide);
            callback.fill_as(&mut deep);
        }
    });
    assert_eq!(stats.callbacks(), 8);
    assert_eq!(
        stats.frames(),
        8_192,
        "the ring ran dry in the last callbacks"
    );
}

#[test]
fn mixing_and_resampling_do_not_allocate_after_new() {
    use takt_audio::{Mixer, Resampler};

    // 5.1 at 44.1 kHz to a stereo device at 48 kHz, and the way down, whose
    // filter is longer.
    let mixer = Mixer::new(6, 0, 2).unwrap();
    let mut up = Resampler::new(2, 44_100, 48_000).unwrap();
    let mut down = Resampler::new(2, 96_000, 44_100).unwrap();
    let source = vec![0.25_f32; 1_024 * 6];
    let mut mixed = vec![0.0_f32; 1_024 * 2];
    let mut out = vec![0.0_f32; 700 * 2];
    let mut produced = 0;
    assert_no_alloc(|| {
        for round in 0..20 {
            let frames = mixer.mix(&source, &mut mixed);
            for resampler in [&mut up, &mut down] {
                let mut rest = &mixed[..frames * 2];
                while !rest.is_empty() {
                    let (consumed, made) = resampler.process(rest, &mut out);
                    rest = &rest[consumed * 2..];
                    produced += made;
                }
                // A seek in the middle, and the end of a track.
                if round == 10 {
                    resampler.reset();
                }
                if round == 19 {
                    while !resampler.is_drained() {
                        produced += resampler.drain(&mut out);
                    }
                }
            }
        }
    });
    assert!(produced > 20_000, "{produced} frames came out");
}

#[test]
fn the_gate_does_not_allocate_on_either_side() {
    use std::sync::Arc;
    use takt_audio::OutputCallback;
    use takt_clock::{AudioMasterClock, ManualMonotonic, MonotonicSource};

    let time = Arc::new(ManualMonotonic::new());
    let clock = AudioMasterClock::new(
        48_000,
        Arc::clone(&time) as Arc<dyn MonotonicSource>,
        20_000_000,
    );
    let (mut tx, rx) = ring(2, 4_800);
    let mut callback = OutputCallback::new(
        rx,
        clock.writer().unwrap(),
        Arc::clone(&time) as Arc<dyn MonotonicSource>,
    );
    // The gate is made here, before the callback runs.
    let gate = callback.gate();
    let stats = callback.stats();
    let sound = [0.5_f32; 700 * 2];
    let mut out = [0.0_f32; 480 * 2];
    let mut narrow = [0_i16; 480 * 2];
    let mut starts = 0;
    assert_no_alloc(|| {
        for round in 0..50 {
            // Closed, flushed, filled, opened; then two callbacks with too
            // little in the ring, so that late frames are dropped as well.
            gate.close();
            callback.fill(&mut out);
            assert!(gate.is_flushed());
            tx.push(&sound);
            assert!(gate.open());
            callback.fill(&mut out);
            starts += usize::from(gate.started_at() == Some(round * 4 * 480 + 480));
            callback.fill_as(&mut narrow);
            tx.push(&sound);
            callback.fill(&mut out);
        }
        let _ = (stats.late_frames(), gate.is_open());
    });
    assert_eq!(starts, 50, "every open reported its device position");
    assert_eq!(stats.late_frames(), 50 * 260);
}
