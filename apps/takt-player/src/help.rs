// SPDX-License-Identifier: GPL-3.0-or-later
//! `takt-player --help` and `-h`: every switch the command line accepts.
//!
//! `main` answers before a window, a sound device or a file is touched.

pub const USAGE: &str = "usage: takt-player [--overlay] [--imported] [--ai-null] [--seconds <n>] [--start=<time>]
                   [--reuse-window] [--] [<file or folder>]...
       takt-player --headless [--fps <n[/d]>] [--hz <n[/d]>] [--seconds <n>] [--mpv <source> | --own <file>]
                   [--mpv-early <microseconds>]
       takt-player --keys
       takt-player --check-start
       takt-player --help | -h
       takt-player --install [--desktop-shortcut] [--payload <folder>] [--install-dir <folder>]
                   [--start-menu-dir <folder>] [--desktop-dir <folder>] [--registry-root HKCU:\\<key>]
                   [--with-libmpv] [--allow-elevated]
       takt-player --uninstall [--yes] [--allow-elevated] [--start-menu-dir <folder>] [--desktop-dir <folder>]
                   [--registry-root HKCU:\\<key>]
The files and folders are the playlist. --start says where the first one starts (312, 05:12 or 01:05:12), as
film.mkv#t=312 does; --reuse-window gives them to the window that is open already; after -- everything is a file.
--overlay shows the diagnostic overlay, --imported sends the pictures to the GPU through a texture another device
wrote (Windows), --ai-null starts the AI service without a model, --seconds closes the window after <n> seconds.
--headless measures the playback loop without a window, for --seconds (default 3): --mpv measures libmpv on a
source (a build with libmpv), --own the own pipeline on a file.
--keys prints the list of keys, --check-start says whether the player would start. --install and --uninstall
(Windows) install the unpacked release this program lies in and remove that install.";

/// Whether the arguments (without the program's name) ask for the help: `--help` or `-h` in front of `--`.
#[must_use]
pub fn wanted(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--help" || arg == "-h")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use super::{USAGE, wanted};

    /// The switches the kit reads for the player: `--check-start` (appkit-check-start) and those of
    /// `--uninstall` (appkit-uninstall).
    const OF_THE_KIT: [&str; 6] = [
        appkit_check_start::SWITCH,
        "--yes",
        "--allow-elevated",
        "--start-menu-dir",
        "--desktop-dir",
        "--registry-root",
    ];

    /// The string literals of `source` that are a switch as a whole: `"--name"`, `"--name="` or `"--"`.
    fn switches(source: &str, found: &mut BTreeSet<String>) {
        for rest in source.split("\"--").skip(1) {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_lowercase() || *c == '-')
                .collect();
            let after = &rest[name.len()..];
            if after.starts_with('"') || after.starts_with("=\"") {
                found.insert(format!("--{name}"));
            }
        }
    }

    /// The switches of every source file below `dir`, its test module left out.
    fn read(dir: &Path, found: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                read(&path, found);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                switches(text.split("\nmod tests {").next().unwrap(), found);
            }
        }
    }

    #[test]
    fn the_usage_names_the_switches_the_source_reads_and_no_other() {
        let mut accepted = BTreeSet::new();
        read(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut accepted,
        );
        accepted.extend(OF_THE_KIT.map(str::to_owned));
        let named: BTreeSet<String> = USAGE
            .split(|c: char| c.is_whitespace() || "[]|,;:()".contains(c))
            .filter(|word| word.starts_with("--"))
            .map(|word| word.split('=').next().unwrap().to_owned())
            .collect();
        assert_eq!(named, accepted);
        assert!(USAGE.contains("--help | -h"));
    }

    #[test]
    fn help_is_asked_for_in_front_of_the_end_of_the_options() {
        let args = |list: &[&str]| list.iter().map(|&a| a.to_owned()).collect::<Vec<_>>();
        assert!(wanted(&args(&["--help"])));
        assert!(wanted(&args(&["a.mkv", "-h"])));
        assert!(wanted(&args(&["--install", "--help"])));
        assert!(!wanted(&args(&["--", "--help"])));
        assert!(!wanted(&args(&["--helps", "h"])));
    }
}
