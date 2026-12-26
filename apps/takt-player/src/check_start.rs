// SPDX-License-Identifier: GPL-3.0-or-later
//! `takt-player --check-start`: would the player start? One line `appkit-check-start/1` (the kit's
//! `appkit-check-start`), with no window, no sound and no file opened.
//!
//! The checks:
//! - **gpu**: a wgpu adapter and device, as the window asks for them (any backend; the software
//!   adapter where there is no GPU, as a CI runner has).
//! - **demux-helper**, **decode-helper**, **audio-decode-helper**: only when `TAKT_PIPELINE=own`
//!   starts the own pipeline, the three helper programs beside the player; they are not run.
//!
//! A green line proves no render: no window is made. The sound falls back to a simulated clock
//! without a device, so it is no condition of the start.

use std::path::{Path, PathBuf};

use appkit_check_start::{Check, Report};
use takt_gpu::{Gpu, GpuOptions, wgpu};

/// A helper program beside the player, as the own pipeline looks for it (`beside_current_exe`).
fn helper(dir: Option<&Path>, name: &str) -> Option<PathBuf> {
    dir.map(|d| d.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
}

/// The adapter and the backend of a device, for the detail of the check.
fn describe(gpu: &Gpu) -> String {
    let info = gpu.adapter.get_info();
    format!("{} ({:?})", info.name, info.backend)
}

/// Whether a wgpu device opens: on any backend, else on the software adapter.
pub fn gpu() -> Check {
    let open = |fallback_adapter| {
        pollster::block_on(Gpu::open(GpuOptions {
            backends: wgpu::Backends::all(),
            fallback_adapter,
        }))
    };
    match open(false) {
        Ok(gpu) => Check::new("gpu", true, describe(&gpu)),
        Err(first) => match open(true) {
            Ok(gpu) => Check::new("gpu", true, format!("software adapter: {}", describe(&gpu))),
            Err(_) => Check::new("gpu", false, first.to_string()),
        },
    }
}

/// The checks of a player in `exe_dir`, started with this `TAKT_PIPELINE`, whose GPU check gave `gpu`.
pub fn report(exe_dir: Option<&Path>, pipeline: Option<&str>, gpu: Check) -> Report {
    let mut checks = vec![gpu];
    if pipeline == Some("own") {
        checks.push(Check::program(
            "demux-helper",
            helper(exe_dir, takt_demux::HELPER_NAME).as_deref(),
        ));
        checks.push(Check::program(
            "decode-helper",
            helper(exe_dir, takt_decode::HELPER_NAME).as_deref(),
        ));
        checks.push(Check::program(
            "audio-decode-helper",
            helper(exe_dir, takt_decode::AUDIO_HELPER_NAME).as_deref(),
        ));
    }
    Report::new(env!("CARGO_PKG_VERSION"), checks)
}

/// The report of this program, as it was started.
pub fn this() -> Report {
    let exe = std::env::current_exe().ok();
    let pipeline = std::env::var("TAKT_PIPELINE").ok();
    report(
        exe.as_deref().and_then(Path::parent),
        pipeline.as_deref(),
        gpu(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helpers_are_asked_only_for_the_own_pipeline() {
        let green = || Check::new("gpu", true, "x");
        let plain = report(None, None, green());
        let names: Vec<&str> = plain.checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["gpu"]);
        assert!(plain.ok);
        let own = report(None, Some("own"), green());
        let names: Vec<&str> = own.checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "gpu",
                "demux-helper",
                "decode-helper",
                "audio-decode-helper"
            ]
        );
        assert!(!own.ok, "no folder: the helpers are not found");
    }

    #[test]
    fn a_helper_beside_the_player_is_found() {
        let dir = std::env::temp_dir().join(format!("takt-check-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            takt_demux::HELPER_NAME,
            takt_decode::HELPER_NAME,
            takt_decode::AUDIO_HELPER_NAME,
        ] {
            std::fs::write(
                dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
                b"",
            )
            .unwrap();
        }
        let r = report(Some(&dir), Some("own"), Check::new("gpu", true, "x"));
        assert!(r.ok, "{r:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_red_gpu_makes_the_answer_red() {
        let r = report(None, None, Check::new("gpu", false, "no GPU device"));
        assert!(!r.ok);
        assert_eq!(r.exit_code(), appkit_check_start::EXIT_RED);
    }
}
