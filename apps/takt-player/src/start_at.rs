// SPDX-License-Identifier: GPL-3.0-or-later
//! Where the first file of the command line starts: `--start=<time>`, or a media fragment behind its name
//! (`film.mkv#t=312`), the form in which the apps of the family write a moment of a video into a text.
//!
//! A time is seconds (`312`, `312.5`), `mm:ss` or `hh:mm:ss`, in whole milliseconds: digits behind the third
//! place are cut off. Behind `#t=` an `npt:` and an end (`10,20`) are read, the end is not used.
//!
//! Only `--start=<time>` in one argument. A player that does not know the option skips it and plays from the
//! start; of `--start 312` it would take `312` for a file.

use std::path::{Path, PathBuf};

/// The latest moment there is, 99:59:59.999: that of the chapters files (`crate::chapters`).
pub const LATEST_MILLIS: i64 = 359_999_999;

/// What the command line asks the player to play.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    /// The files and folders, without their fragments.
    pub files: Vec<PathBuf>,
    /// Where the first entry starts, in milliseconds.
    pub start: Option<i64>,
    /// Why a start that was asked for is not taken: a line for the bar.
    pub problem: Option<String>,
}

/// The value of the last `--start=` in front of `--`; empty for a bare `--start`.
#[must_use]
pub fn option(args: &[String]) -> Option<&str> {
    args.iter()
        .take_while(|arg| *arg != "--")
        .filter_map(|arg| {
            if arg == "--start" {
                Some("")
            } else {
                arg.strip_prefix("--start=")
            }
        })
        .last()
}

/// The files of the command line without their fragments, and where the first one starts: `option` says it
/// before a fragment does. A file that is there under its whole name is that file, whatever the name holds.
#[must_use]
pub fn asked(files: Vec<PathBuf>, option: Option<&str>) -> Asked {
    let mut fragment = None;
    let files = files
        .into_iter()
        .enumerate()
        .map(|(index, file)| {
            let Some((name, time)) = split_fragment(&file) else {
                return file;
            };
            if index == 0 {
                fragment = Some(time);
            }
            name
        })
        .collect();
    let (time, text) = match (option, fragment) {
        (Some(text), _) => (parse(text), text.to_owned()),
        (None, Some(text)) => (parse_fragment(&text), text),
        (None, None) => {
            return Asked {
                files,
                ..Asked::default()
            };
        }
    };
    let problem = time
        .is_none()
        .then(|| format!("no start time: \"{text}\" (like 312, 312.5, 05:12 or 01:05:12)"));
    Asked {
        files,
        start: time,
        problem,
    }
}

/// `file` without its `#t=...`, and what stands behind the `=`.
fn split_fragment(file: &Path) -> Option<(PathBuf, String)> {
    let (name, fragment) = file.to_str()?.rsplit_once("#t=")?;
    if name.is_empty() || fragment.contains(['/', '\\']) || file.exists() {
        return None;
    }
    // Other dimensions of a fragment (`&xywh=`) are none of the player's.
    let time = fragment.split('&').next().unwrap_or_default();
    Some((PathBuf::from(name), time.to_owned()))
}

/// The start of a temporal fragment: `10`, `npt:10`, `10,20`, `,20` (from the start).
fn parse_fragment(text: &str) -> Option<i64> {
    let text = text.strip_prefix("npt:").unwrap_or(text);
    match text.split_once(',') {
        Some(("", end)) => parse(end).map(|_| 0),
        Some((start, _)) => parse(start),
        None => parse(text),
    }
}

/// A time in milliseconds; `None` for what is none, or later than [`LATEST_MILLIS`].
#[must_use]
pub fn parse(text: &str) -> Option<i64> {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, thousandths(fraction)?),
        None => (text, 0),
    };
    let parts: Vec<&str> = whole.split(':').collect();
    let seconds = match parts[..] {
        [seconds] => number(seconds, usize::MAX)?,
        [minutes, seconds] => sixtieth(minutes)? * 60 + sixtieth(seconds)?,
        [hours, minutes, seconds] => {
            (number(hours, 2)? * 60 + sixtieth(minutes)?) * 60 + sixtieth(seconds)?
        }
        _ => return None,
    };
    seconds
        .checked_mul(1_000)?
        .checked_add(fraction)
        .filter(|&millis| millis <= LATEST_MILLIS)
}

/// Digits only, at most `most` of them: no sign, no exponent.
fn number(text: &str, most: usize) -> Option<i64> {
    let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    (digits && text.len() <= most)
        .then(|| text.parse().ok())
        .flatten()
}

/// Minutes or seconds beside a larger part: 0 to 59.
fn sixtieth(text: &str) -> Option<i64> {
    number(text, 2).filter(|&value| value < 60)
}

/// The digits behind the point as milliseconds.
fn thousandths(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits: String = text.chars().chain("00".chars()).take(3).collect();
    digits.parse().ok()
}

/// A position for a person: `5:12`, `1:05:12`.
#[must_use]
pub fn label(millis: i64) -> String {
    let seconds = millis.max(0) / 1_000;
    let (hours, minutes, seconds) = (seconds / 3_600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|&a| a.to_owned()).collect()
    }

    fn named(list: &[&str]) -> Vec<PathBuf> {
        list.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn a_time_is_seconds_or_a_clock_in_whole_milliseconds() {
        for (text, millis) in [
            ("0", 0),
            ("312", 312_000),
            ("312.5", 312_500),
            ("312.000", 312_000),
            ("0.0419", 41),
            ("05:12", 312_000),
            ("5:12.25", 312_250),
            ("01:05:12", 3_912_000),
            ("1:05:12.007", 3_912_007),
            ("99:59:59.999", LATEST_MILLIS),
            ("359999.999", LATEST_MILLIS),
        ] {
            assert_eq!(parse(text), Some(millis), "{text}");
        }
    }

    #[test]
    fn what_is_no_time_is_refused() {
        for text in [
            "",
            " 5",
            "-1",
            "+5",
            "1e3",
            "NaN",
            "inf",
            "5s",
            "5.",
            ".5",
            "1.2.3",
            "05:60",
            "60:00",
            "1:60:00",
            "100:00:00",
            "1:2:3:4",
            ":12",
            "5:",
            "5:012",
            "360000",
            "99999999999999999999999",
            "\u{0665}",
        ] {
            assert_eq!(parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_option_is_one_argument_in_front_of_the_files() {
        assert_eq!(option(&args(&["--start=312", "a.mkv"])), Some("312"));
        assert_eq!(option(&args(&["--start=1", "--start=2"])), Some("2"));
        assert_eq!(option(&args(&["--start", "312"])), Some(""));
        assert_eq!(option(&args(&["a.mkv", "--", "--start=5"])), None);
        assert_eq!(option(&args(&["--started=5"])), None);
    }

    #[test]
    fn a_fragment_says_where_the_first_file_starts() {
        let start = |name: &str| {
            let asked = asked(named(&[name]), None);
            assert_eq!(asked.files, named(&["no such film.mkv"]), "{name}");
            (asked.start, asked.problem.is_some())
        };
        assert_eq!(start("no such film.mkv#t=312"), (Some(312_000), false));
        assert_eq!(
            start("no such film.mkv#t=npt:05:12"),
            (Some(312_000), false)
        );
        assert_eq!(start("no such film.mkv#t=10,20"), (Some(10_000), false));
        assert_eq!(start("no such film.mkv#t=,20"), (Some(0), false));
        assert_eq!(
            start("no such film.mkv#t=7&xywh=1,2,3,4"),
            (Some(7_000), false)
        );
        // Not a time: the film is meant all the same, and the bar says why it starts at 0.
        assert_eq!(start("no such film.mkv#t=soon"), (None, true));
        assert_eq!(start("no such film.mkv#t="), (None, true));
    }

    #[test]
    fn the_option_goes_before_the_fragment_and_only_the_first_file_counts() {
        let both = asked(named(&["a.mkv#t=5", "b.mkv#t=9"]), Some("1:00"));
        assert_eq!(both.files, named(&["a.mkv", "b.mkv"]));
        assert_eq!((both.start, both.problem), (Some(60_000), None));
        let second = asked(named(&["a.mkv", "b.mkv#t=9"]), None);
        assert_eq!(second.files, named(&["a.mkv", "b.mkv"]));
        assert_eq!((second.start, second.problem), (None, None));
        let bare = asked(named(&["a.mkv"]), Some(""));
        assert!(bare.start.is_none() && bare.problem.unwrap().contains("no start time"));
        assert_eq!(asked(Vec::new(), None), Asked::default());
    }

    #[test]
    fn a_file_that_has_a_fragment_in_its_name_is_that_file() {
        let dir = std::env::temp_dir().join(format!("takt-start-at-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let odd = dir.join("take#t=5");
        std::fs::write(&odd, "x").unwrap();
        let whole = asked(vec![odd.clone()], None);
        let ended = asked(vec![dir.join("take#t=5#t=7")], None);
        // A folder of that name is no fragment either.
        let below = asked(vec![dir.join("part#t=5").join("film.mkv")], None);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((whole.files, whole.start), (vec![odd.clone()], None));
        assert_eq!((ended.files, ended.start), (vec![odd], Some(7_000)));
        assert_eq!(below.files, [dir.join("part#t=5").join("film.mkv")]);
        assert_eq!(below.problem, None);
    }

    #[test]
    fn a_label_is_a_clock() {
        assert_eq!(label(0), "0:00");
        assert_eq!(label(312_999), "5:12");
        assert_eq!(label(3_912_000), "1:05:12");
        assert_eq!(label(-5), "0:00");
    }
}
