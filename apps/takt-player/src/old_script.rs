// SPDX-License-Identifier: GPL-3.0-or-later
//! The `uninstall.ps1` an earlier install left beside the player.
//!
//! The player removes itself now, so the script goes with the next install and with the uninstall,
//! but only when it is a text an install had: a file of this name that somebody wrote or changed
//! is theirs.

use std::fs;
use std::path::Path;

/// Length and checksum (FNV-1a, 64 bit) of every `scripts/uninstall.ps1` that was on `main` while
/// installs carried it, without carriage returns, oldest first. No more are added: no install
/// carries the script any longer. The checksum only has to tell a changed file from an unchanged
/// one, nobody gains anything by forging it; so it is none that needs a crate.
const SHIPPED: [(usize, u64); 5] = [
    (2_349, 0xef62_018c_b6e2_6c75),
    (2_493, 0xbc70_e3df_5b01_b1a6),
    (5_934, 0x3203_9101_0e91_fab8),
    (6_145, 0x66ee_6946_430e_c334),
    (6_265, 0x8d32_e75a_ac9e_2934),
];

/// What became of the script.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The files that went.
    pub removed: Vec<String>,
    /// Whole lines about files that stay.
    pub kept: Vec<String>,
}

/// Removes the script, and the `.new` and `.old` of an install that was cut short, from `install`.
pub fn remove(install: &Path) -> Outcome {
    remove_known(install, &SHIPPED)
}

fn remove_known(install: &Path, known: &[(usize, u64)]) -> Outcome {
    let mut outcome = Outcome::default();
    for name in ["uninstall.ps1", "uninstall.ps1.new", "uninstall.ps1.old"] {
        let file = install.join(name);
        // No link: what it leads to is not a file of the install.
        if !fs::symlink_metadata(&file).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        let shipped = fs::read(&file).is_ok_and(|text| known.contains(&mark(&text)));
        let why = if shipped {
            match fs::remove_file(&file) {
                Ok(()) => {
                    outcome.removed.push(file.display().to_string());
                    continue;
                }
                Err(e) => e.to_string(),
            }
        } else {
            "its text is not one an install had; takt no longer uses it".to_owned()
        };
        outcome
            .kept
            .push(format!("kept {} ({why})", file.display()));
    }
    outcome
}

/// The length and the checksum of `text` without carriage returns.
fn mark(text: &[u8]) -> (usize, u64) {
    text.iter().filter(|byte| **byte != b'\r').fold(
        (0, 0xcbf2_9ce4_8422_2325),
        |(len, sum), byte| {
            (
                len + 1,
                (sum ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_script_an_install_had_goes() {
        let dir = std::env::temp_dir().join(format!("takt-old-script-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let known = [mark(b"line one\nline two\n")];
        assert_eq!(remove_known(&dir, &known), Outcome::default());

        let file = dir.join("uninstall.ps1");
        for text in ["line one\nline two\n", "line one\r\nline two\r\n"] {
            fs::write(&file, text).unwrap();
            fs::write(dir.join("uninstall.ps1.old"), text).unwrap();
            let outcome = remove_known(&dir, &known);
            assert_eq!(outcome.removed.len(), 2, "{outcome:?}");
            assert_eq!(outcome.kept, Vec::<String>::new());
            assert!(!file.exists());
        }

        // As long as the known one, with one letter changed.
        fs::write(&file, "line one\nline twO\n").unwrap();
        let outcome = remove_known(&dir, &known);
        assert_eq!(outcome.removed, Vec::<String>::new());
        assert!(
            outcome.kept[0].contains("not one an install had"),
            "{outcome:?}"
        );
        assert!(file.is_file());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_checksum_is_fnv_1a() {
        // The test values of the authors of the function.
        assert_eq!(mark(b""), (0, 0xcbf2_9ce4_8422_2325));
        assert_eq!(mark(b"a"), (1, 0xaf63_dc4c_8601_ec8c));
        assert_eq!(mark(b"foobar"), (6, 0x8594_4171_f739_67e8));
    }
}
