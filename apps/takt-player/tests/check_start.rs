// SPDX-License-Identifier: GPL-3.0-or-later
//! `takt-player --check-start`: the player answers in one line `appkit-check-start/1` without a
//! window; the own pipeline adds its helpers; wrong usage is exit 2.

use std::process::Command;

fn ask(extra: &[&str], pipeline: Option<&str>) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_takt-player"));
    cmd.arg("--check-start")
        .args(extra)
        .env("TAKT_AUDIO", "sim");
    match pipeline {
        Some(p) => cmd.env("TAKT_PIPELINE", p),
        None => cmd.env_remove("TAKT_PIPELINE"),
    };
    let out = cmd.output().expect("the player runs");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn names(line: &str) -> (serde_json::Value, Vec<String>) {
    let v: serde_json::Value = serde_json::from_str(line).unwrap();
    let names = v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_owned())
        .collect();
    (v, names)
}

#[test]
fn check_start_answers_in_one_line_without_a_window() {
    let (code, out, err) = ask(&[], None);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 1, "one line: {out}{err}");
    let (v, names) = names(lines[0]);
    assert_eq!(v["schema"], "appkit-check-start/1");
    assert_eq!(v["proves"], "no window");
    assert_eq!(names, ["gpu"]);
    // a machine without any adapter, not even the software one, is red: the exit says what the line says
    assert_eq!(code, i32::from(v["ok"] != true), "{}", lines[0]);
}

#[test]
fn the_own_pipeline_asks_for_its_helpers() {
    let (code, out, _) = ask(&[], Some("own"));
    let (v, names) = names(out.trim());
    assert_eq!(
        names,
        [
            "gpu",
            "demux-helper",
            "decode-helper",
            "audio-decode-helper"
        ]
    );
    assert_eq!(code, i32::from(v["ok"] != true), "{out}");
}

#[test]
fn check_start_with_other_arguments_is_wrong_usage() {
    let (code, out, err) = ask(&["--overlay"], None);
    assert_eq!(code, 2, "{out}{err}");
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("--overlay"), "{err}");
}
