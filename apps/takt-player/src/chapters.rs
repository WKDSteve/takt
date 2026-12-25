// SPDX-License-Identifier: GPL-3.0-or-later
//! The chapters of a video: the WebVTT file `<name>.chapters.vtt` beside it, as the apps of the family write it.
//!
//! ```text
//! WEBVTT
//!
//! 00:00:00.000 --> 00:05:12.000
//! Introduction
//! ```
//!
//! The reader takes and leaves out what the engine of the apps does (`lua/tasks_nvim/chapters.lua` of tasks.nvim,
//! as of 7b5607f), so both show the same chapters; the tests are its cases. On top of that a title loses the
//! characters that turn the direction of writing, and is cut at [`MAX_TITLE`]. The file is foreign text: it has a
//! limit, and nothing in it names another file.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use crate::start_at::LATEST_MILLIS;

/// The ending of a chapters file, behind the name of the video without its own ending.
pub const SUFFIX: &str = ".chapters.vtt";
/// The most chapters of one video.
const MAX_CHAPTERS: usize = 500;
/// The longest title, in characters.
const MAX_TITLE: usize = 300;
/// The largest file that is read.
const MAX_BYTES: u64 = 1 << 20;

/// A part of a video with a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chapter {
    /// Where it starts, in milliseconds.
    pub start: i64,
    /// Where it ends; `None` for the end of the video.
    pub end: Option<i64>,
    /// Its title, one line.
    pub title: String,
}

/// What a file holds that was not taken, or not as it stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    /// It does not begin with `WEBVTT`: nothing is read.
    Header,
    /// Not a chapter: no time, an end before its start, no title.
    Cue,
    /// It starts before the one in front of it in the file.
    Order,
    /// It starts before the end of the one before.
    Overlap,
    /// More than [`MAX_CHAPTERS`]; the rest is left out.
    TooMany,
}

/// The chapters of a file by their start, and the faults with their lines (from 1).
#[derive(Debug, Default)]
pub struct Parsed {
    pub chapters: Vec<Chapter>,
    faults: Vec<(usize, Fault)>,
}

impl Parsed {
    /// What the person does not see of the file, in a line. A wrong order and an overlap lose nothing.
    #[must_use]
    pub fn complaint(&self) -> Option<String> {
        let mut lost = self
            .faults
            .iter()
            .filter(|(_, fault)| !matches!(fault, Fault::Order | Fault::Overlap));
        let (line, fault) = lost.next()?;
        let what = match fault {
            Fault::Header => {
                return Some("chapters: the file does not begin with WEBVTT".to_owned());
            }
            Fault::TooMany => {
                return Some(format!("chapters: only the first {MAX_CHAPTERS} are shown"));
            }
            _ => format!("chapters: line {line} is no chapter"),
        };
        Some(match lost.count() {
            0 => what,
            more => format!("{what}, nor are {more} more"),
        })
    }
}

/// Whether `path` names a chapters file.
#[must_use]
pub fn is_chapters(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().ends_with(SUFFIX))
}

/// The chapters file of `video`: the same folder, the name without its ending.
#[must_use]
pub fn file_of(video: &Path) -> PathBuf {
    let mut name = video.file_stem().unwrap_or_default().to_owned();
    name.push(SUFFIX);
    video.with_file_name(name)
}

/// Reads the chapters file of `video`; `None` when there is none.
///
/// # Errors
///
/// Why a file that is there is not read, in a line.
pub fn read(video: &Path) -> Option<Result<Parsed, String>> {
    let file = file_of(video);
    let meta = std::fs::symlink_metadata(&file).ok()?;
    // A link can lead anywhere, to a share of the network as well; a pipe would never end.
    if !meta.is_file() {
        return Some(Err("chapters: not a file of its own, not read".to_owned()));
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(&file)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes));
    Some(match read {
        Err(e) => Err(format!("chapters: {e}")),
        Ok(_) if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_BYTES => {
            Err("chapters: the file is larger than a megabyte, not read".to_owned())
        }
        Ok(_) => Ok(parse(&String::from_utf8_lossy(&bytes))),
    })
}

/// Reads the text of a chapters file. What cannot be taken is left out, the rest is there.
#[must_use]
pub fn parse(text: &str) -> Parsed {
    let mut out = Parsed::default();
    let text = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let headed = lines.first().is_some_and(|line| {
        line.strip_prefix("WEBVTT")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
    });
    if !headed {
        out.faults.push((1, Fault::Header));
        return out;
    }
    // Blocks of lines, parted by empty ones; the first one is the header.
    let mut found: Vec<(usize, Chapter)> = Vec::new();
    let mut first = 0;
    for block in lines.split(|line| line.is_empty()) {
        let at = first;
        first += block.len() + 1;
        if at == 0 || block.is_empty() {
            continue;
        }
        let Some(timing) = block.iter().take(2).position(|line| line.contains("-->")) else {
            if !is_aside(block[0]) {
                out.faults.push((at + 1, Fault::Cue));
            }
            continue;
        };
        let line = at + timing + 1;
        match chapter(block[timing], &block[timing + 1..]) {
            Some(chapter) => found.push((line, chapter)),
            None => out.faults.push((line, Fault::Cue)),
        }
    }
    for pair in found.windows(2) {
        if pair[1].1.start < pair[0].1.start {
            out.faults.push((pair[1].0, Fault::Order));
        }
    }
    found.sort_by_key(|(line, chapter)| (chapter.start, *line));
    let mut before = 0;
    for (index, (line, mut chapter)) in found.into_iter().enumerate() {
        if index >= MAX_CHAPTERS {
            out.faults.push((line, Fault::TooMany));
            break;
        }
        if chapter.start < before {
            out.faults.push((line, Fault::Overlap));
        }
        before = chapter.end.unwrap_or(LATEST_MILLIS);
        chapter.end = chapter.end.filter(|&end| end < LATEST_MILLIS);
        out.chapters.push(chapter);
    }
    out.faults.sort_by_key(|&(line, _)| line);
    out
}

/// A note, a style or a region: no chapter, and no fault either.
fn is_aside(line: &str) -> bool {
    let line = line.trim_end();
    matches!(line, "STYLE" | "REGION")
        || line
            .strip_prefix("NOTE")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// The chapter of a line of times and the lines below it.
fn chapter(times: &str, words: &[&str]) -> Option<Chapter> {
    let (from, to) = times.split_once("-->")?;
    let to = to.trim_start();
    // Behind the end stand settings for the place on the screen.
    let to = to
        .find(|c: char| !matches!(c, '0'..='9' | ':' | '.'))
        .map_or(to, |end| &to[..end]);
    let (start, end) = (time(from.trim())?, time(to)?);
    let title = plain(&words.join(" "));
    (end > start && !title.is_empty()).then_some(Chapter {
        start,
        end: Some(end),
        title,
    })
}

/// A WebVTT time, `mm:ss.ttt` or `hh:mm:ss.ttt`, in milliseconds.
fn time(text: &str) -> Option<i64> {
    let (clock, thousandths) = text.split_once('.')?;
    let number = |text: &str, digits: std::ops::RangeInclusive<usize>| {
        (digits.contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<i64>().ok())
            .flatten()
    };
    let parts: Vec<&str> = clock.split(':').collect();
    let (hours, minutes, seconds) = match parts[..] {
        [minutes, seconds] => (0, minutes, seconds),
        [hours, minutes, seconds] => (number(hours, 2..=3)?, minutes, seconds),
        _ => return None,
    };
    let sixtieth = |text| number(text, 2..=2).filter(|&value| value < 60);
    let seconds = (hours * 60 + sixtieth(minutes)?) * 60 + sixtieth(seconds)?;
    let millis = seconds * 1_000 + number(thousandths, 3..=3)?;
    (millis <= LATEST_MILLIS).then_some(millis)
}

/// The words of a title: without tags, entities resolved, spaces as one.
fn plain(text: &str) -> String {
    let mut words = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let Some(close) = rest[open..].find('>') else {
            break;
        };
        words.push_str(&rest[..open]);
        rest = &rest[open + close + 1..];
    }
    words.push_str(rest);
    let words = resolved(&words);
    let kept: String = words
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|&c| !turns_writing(c))
        .collect();
    let line = kept.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
    line.chars().take(MAX_TITLE).collect()
}

/// `text` with the named entities of WebVTT resolved, each once; any other stays as it is.
fn resolved(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let known = [
            ("&amp;", "&"),
            ("&lt;", "<"),
            ("&gt;", ">"),
            ("&nbsp;", " "),
            ("&lrm;", ""),
            ("&rlm;", ""),
        ]
        .into_iter()
        .find(|(entity, _)| rest.starts_with(entity));
        let (taken, stands_for) = known.unwrap_or(("&", "&"));
        out.push_str(stands_for);
        rest = &rest[taken.len()..];
    }
    out.push_str(rest);
    out
}

/// The marks that turn or isolate the direction of writing: a title could show something else than it says.
fn turns_writing(c: char) -> bool {
    matches!(
        u32::from(c),
        0x061c | 0x200e | 0x200f | 0x202a..=0x202e | 0x2066..=0x2069
    )
}

/// The chapter at `now`: the last one that has started and not ended.
#[must_use]
pub fn current(chapters: &[Chapter], now: i64) -> Option<usize> {
    chapters
        .iter()
        .rposition(|chapter| chapter.start <= now)
        .filter(|&index| chapters[index].end.is_none_or(|end| now < end))
}

/// A film that was sent to the start of a chapter may stand a frame before it: its clock follows a picture.
const LANDED_MILLIS: i64 = 100;

/// Where the next chapter after `now` starts.
#[must_use]
pub fn next(chapters: &[Chapter], now: i64) -> Option<i64> {
    chapters
        .iter()
        .map(|chapter| chapter.start)
        .find(|&start| start > now.saturating_add(LANDED_MILLIS))
}

/// Within this time after its start a step back leaves the chapter, later it goes to its start.
const BACK_MILLIS: i64 = 2_000;

/// Where a step back from `now` goes: the start of the chapter, or shortly after it that of the one before.
/// The first chapter has none before it: there it is its own start.
#[must_use]
pub fn previous(chapters: &[Chapter], now: i64) -> Option<i64> {
    let landed = now.saturating_add(LANDED_MILLIS);
    let at = chapters.iter().rposition(|c| c.start <= landed)?;
    let just_begun = now.saturating_sub(chapters[at].start) < BACK_MILLIS;
    let to = if just_begun { at.saturating_sub(1) } else { at };
    Some(chapters[to].start)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chapter(start: i64, end: Option<i64>, title: &str) -> Chapter {
        Chapter {
            start,
            end,
            title: title.to_owned(),
        }
    }

    // The cases of `TESTS/tasks_chapters_spec.lua` (tasks.nvim, 7b5607f), with its results.
    const FULL: &str = "WEBVTT - a title\nKind: chapters\n\nNOTE made by hand\n\nintro\n\
        00:00.000 --> 01:01.500 align:start\n<v Anna>Start</v> &amp; Ziel\nin two lines\n\n\n\
        00:01:01.500 --> 99:59:59.999\nEnde &lt;b&gt;\n";
    const ODD: &str = "WEBVTT\n\n00:20.000 --> 00:30.000\nlate\n\n00:10.000 --> 00:25.000\nearly\n\n\
        00:50.000 --> 00:40.000\nbackwards\n\n00:61.000 --> 00:70.000\nno such second\n\n\
        01:00.000 --> 02:00.000\n\njust words\n";

    #[test]
    fn a_file_reads_as_in_the_engine_whatever_ends_its_lines() {
        let want = [
            chapter(0, Some(61_500), "Start & Ziel in two lines"),
            chapter(61_500, None, "Ende <b>"),
        ];
        for text in [
            FULL.to_owned(),
            FULL.replace('\n', "\r\n"),
            FULL.replace('\n', "\r"),
            format!("\u{feff}{FULL}"),
        ] {
            let parsed = parse(&text);
            assert_eq!(parsed.chapters, want, "{text:?}");
            assert_eq!(parsed.faults, []);
            assert_eq!(parsed.complaint(), None);
        }
    }

    #[test]
    fn what_is_no_chapter_is_left_out_and_named_with_its_line() {
        let parsed = parse(ODD);
        let titles: Vec<&str> = parsed.chapters.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, ["early", "late"]);
        assert_eq!(
            parsed.faults,
            [
                (3, Fault::Overlap),
                (6, Fault::Order),
                (9, Fault::Cue),
                (12, Fault::Cue),
                (15, Fault::Cue),
                (17, Fault::Cue),
            ]
        );
        assert_eq!(
            parsed.complaint().as_deref(),
            Some("chapters: line 9 is no chapter, nor are 3 more")
        );
    }

    #[test]
    fn without_its_header_nothing_is_read() {
        assert!(parse("WEBVTT").faults.is_empty() && parse("WEBVTT").chapters.is_empty());
        for text in ["", "WEBVTTX\n\n00:00.000 --> 00:01.000\na\n"] {
            let parsed = parse(text);
            assert_eq!(parsed.faults, [(1, Fault::Header)], "{text:?}");
            assert!(parsed.chapters.is_empty() && parsed.complaint().is_some());
        }
    }

    #[test]
    fn there_are_at_most_five_hundred() {
        let mut text = "WEBVTT\n".to_owned();
        for n in 0..=MAX_CHAPTERS {
            let (m, s) = (n / 60, n % 60);
            text.push_str(&format!("\n{m:02}:{s:02}.000 --> {m:02}:{s:02}.500\nc\n"));
        }
        let parsed = parse(&text);
        assert_eq!(parsed.chapters.len(), MAX_CHAPTERS);
        assert_eq!(parsed.faults.first().map(|f| f.1), Some(Fault::TooMany));
    }

    #[test]
    fn a_title_is_one_plain_line() {
        let title = |words: &str| {
            let parsed = parse(&format!("WEBVTT\n\n00:00.000 --> 00:01.000\n{words}\n"));
            parsed.chapters.first().map(|c| c.title.clone())
        };
        assert_eq!(
            title("A --&gt; B &amp;amp; &lt;c&gt;").as_deref(),
            Some("A --> B &amp; <c>")
        );
        assert_eq!(title("a\tb \u{7} c").as_deref(), Some("a b c"));
        assert_eq!(title("1 < 2 &copy; &").as_deref(), Some("1 < 2 &copy; &"));
        assert_eq!(
            title("abc\u{202e}gpj.exe\u{2069}").as_deref(),
            Some("abcgpj.exe")
        );
        assert_eq!(title("<i></i>"), None);
        assert_eq!(
            title(&"\u{fc}".repeat(400)).map(|t| t.chars().count()),
            Some(MAX_TITLE)
        );
    }

    /// Foreign bytes: every beginning of a file, every byte of it replaced. Nothing panics, and what comes out
    /// keeps its promises.
    #[test]
    fn a_damaged_file_gives_chapters_in_order_or_none() {
        let check = |bytes: &[u8]| {
            let parsed = parse(&String::from_utf8_lossy(bytes));
            for pair in parsed.chapters.windows(2) {
                assert!(pair[0].start <= pair[1].start);
            }
            for c in &parsed.chapters {
                assert!(
                    c.start >= 0 && c.end.is_none_or(|end| end > c.start && end < LATEST_MILLIS)
                );
                assert!(!c.title.is_empty() && !c.title.contains(char::is_control));
            }
        };
        for text in [FULL, ODD] {
            for end in 0..=text.len() {
                check(&text.as_bytes()[..end]);
            }
            for at in 0..text.len() {
                for byte in [0, b'\n', b'\r', b'<', b'&', b':', b'9', 0xc3, 0xff] {
                    let mut bytes = text.as_bytes().to_vec();
                    bytes[at] = byte;
                    check(&bytes);
                }
            }
        }
    }

    #[test]
    fn the_file_lies_beside_the_video_under_its_name() {
        assert_eq!(
            file_of(Path::new("films/a.b.webm")),
            Path::new("films/a.b.chapters.vtt")
        );
        assert!(is_chapters(Path::new("films/a.Chapters.VTT")));
        assert!(!is_chapters(Path::new("films/a.vtt")));
    }

    #[test]
    fn a_file_that_is_missing_too_large_or_no_file_is_told_apart() {
        let dir = std::env::temp_dir().join(format!("takt-chapters-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("folder.chapters.vtt")).unwrap();
        std::fs::write(dir.join("good.chapters.vtt"), FULL).unwrap();
        let large = usize::try_from(MAX_BYTES).unwrap() + 1;
        std::fs::write(dir.join("large.chapters.vtt"), vec![b'W'; large]).unwrap();
        let read = |name: &str| read(&dir.join(name));
        let (missing, folder) = (read("none.mkv"), read("folder.mkv"));
        let (good, large) = (read("good.mkv"), read("large.mkv"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(missing.is_none());
        assert!(folder.unwrap().is_err_and(|why| why.contains("not a file")));
        assert_eq!(good.unwrap().unwrap().chapters.len(), 2);
        assert!(large.unwrap().is_err_and(|why| why.contains("megabyte")));
    }

    #[test]
    fn the_steps_go_from_start_to_start() {
        let list = [
            chapter(1_000, Some(10_000), "a"),
            chapter(10_000, Some(20_000), "b"),
            chapter(30_000, None, "c"),
        ];
        // Before the first, in it, in the gap, in the last.
        for (now, at, forward, back) in [
            (0, None, Some(1_000), None),
            (1_000, Some(0), Some(10_000), Some(1_000)),
            (9_800, Some(0), Some(10_000), Some(1_000)),
            // A frame before the start it was sent to: the step goes on, not to the same place again.
            (9_960, Some(0), Some(30_000), Some(1_000)),
            (10_000, Some(1), Some(30_000), Some(1_000)),
            (12_000, Some(1), Some(30_000), Some(10_000)),
            (25_000, None, Some(30_000), Some(10_000)),
            (31_000, Some(2), None, Some(10_000)),
            (90_000, Some(2), None, Some(30_000)),
        ] {
            assert_eq!(current(&list, now), at, "at {now}");
            assert_eq!(next(&list, now), forward, "on from {now}");
            assert_eq!(previous(&list, now), back, "back from {now}");
        }
        // Chapters shorter than the time of a step back: one at a time all the same.
        let short = [0, 1_200, 2_400].map(|start| chapter(start, None, "x"));
        assert_eq!(previous(&short, 2_400), Some(1_200));
        assert_eq!(previous(&short, 1_190), Some(0));
        assert_eq!(
            (next(&[], 5), previous(&[], 5), current(&[], 5)),
            (None, None, None)
        );
    }
}
