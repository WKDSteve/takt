// SPDX-License-Identifier: GPL-3.0-or-later
//! `takt-player --help` and `-h` print the usage and end: no window, nothing else done.

use std::process::Command;

#[test]
fn help_prints_the_usage_and_exits() {
    for switch in ["--help", "-h"] {
        // `--keys` behind it: a player that does not know the help prints the keys instead of
        // opening a window.
        let out = Command::new(env!("CARGO_BIN_EXE_takt-player"))
            .args([switch, "--keys"])
            .output()
            .expect("the player runs");
        let said = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(0), "{switch}: {said}");
        assert!(said.starts_with("usage: takt-player "), "{switch}: {said}");
    }
}
