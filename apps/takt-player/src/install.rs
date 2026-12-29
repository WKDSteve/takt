// SPDX-License-Identifier: GPL-3.0-or-later
//! `takt-player --install` (Windows): the player puts the release it lies in in place, in its own
//! process.
//!
//! The counterpart of `--uninstall` ([`crate::uninstall`]). The work is `appkit-install`'s (a crate
//! of the author's kit, MIT): the unpacked zip is checked before anything is written, the files go
//! in place all or nothing, then the Start menu entry, the desktop shortcut when it is asked for,
//! and the entry in Settings > Apps are made; a step that fails takes the earlier ones back. No
//! script is run, so no execution policy is in the way and no download has to lose its
//! Mark-of-the-Web.
//!
//! Here is what only takt has: the layout of its release, where the places come from (the options,
//! the `TAKT_*` variables, the folders of the user), libmpv of a build from the checkout, and what
//! is said about a player that runs: Windows lets a running program be renamed, so it goes on with
//! the old one until it is closed.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use appkit_install::{Native, Places, Product, System};

use crate::install_sys::{self, Folder};

const PROGRAM: &str = "takt-player.exe";
/// Beside the player in an install from a checkout that links it; never part of a release.
const LIBMPV: &str = "libmpv-2.dll";

/// takt as the rolling zip holds it (`scripts/package-release.ps1`).
const PRODUCT: Product = Product {
    name: "takt",
    display_name: "Takt",
    publisher: "WKDSteve",
    description: "Takt: media player",
    link: "Takt.lnk",
    program: PROGRAM,
    program_dir: "",
    programs: &[PROGRAM],
    top_level: &[PROGRAM, "LICENSE", "README.md", "VERSION"],
    not_installed: &[],
    required: &["LICENSE", "README.md"],
    swept_dirs: &[],
    // Of an earlier install from the checkout: the program installed now does not load it.
    legacy: &[LIBMPV, "libmpv-2.dll.old"],
};

/// The same with the libmpv the player links (`--with-libmpv`, `scripts/build-install.ps1`): the
/// player does not start without it.
const WITH_LIBMPV: Product = Product {
    top_level: &[PROGRAM, LIBMPV, "LICENSE", "README.md", "VERSION"],
    required: &[LIBMPV, "LICENSE", "README.md"],
    legacy: &[],
    ..PRODUCT
};

const USAGE: &str = "usage: takt-player --install [--desktop-shortcut] [--payload <folder>] [--install-dir <folder>]
                             [--start-menu-dir <folder>] [--desktop-dir <folder>] [--registry-root HKCU:\\<key>]
                             [--with-libmpv] [--allow-elevated]
A place that is not named comes from TAKT_INSTALL_DIR, TAKT_START_MENU_DIR, TAKT_DESKTOP_DIR or
TAKT_REGISTRY_ROOT, else it is %LOCALAPPDATA%\\takt\\bin, the Start menu and the desktop of the user and
HKCU:\\Software. Without --payload the folder of this program is installed.";

/// What the command line asks for.
#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    payload: Option<String>,
    install: Option<String>,
    start_menu: Option<String>,
    desktop: Option<String>,
    registry_root: Option<String>,
    desktop_shortcut: bool,
    with_libmpv: bool,
    allow_elevated: bool,
}

/// Reads the arguments after `--install`.
fn parse(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let slot = match arg.as_str() {
            "--payload" => &mut options.payload,
            "--install-dir" => &mut options.install,
            "--start-menu-dir" => &mut options.start_menu,
            "--desktop-dir" => &mut options.desktop,
            "--registry-root" => &mut options.registry_root,
            flag => {
                match flag {
                    "--desktop-shortcut" => options.desktop_shortcut = true,
                    "--with-libmpv" => options.with_libmpv = true,
                    "--allow-elevated" => options.allow_elevated = true,
                    other => return Err(format!("--install does not go with {other}")),
                }
                continue;
            }
        };
        match args.next() {
            Some(value) if !value.is_empty() => *slot = Some(value),
            _ => return Err(format!("{arg} needs a value after it")),
        }
    }
    Ok(options)
}

/// An absolute folder that is not a drive root, without a trailing separator.
fn place(dir: &str) -> Result<PathBuf, String> {
    let path = Path::new(dir);
    if dir.contains('"') || !path.is_absolute() {
        return Err(format!("not an absolute path: '{dir}'"));
    }
    let whole = std::path::absolute(path).map_err(|e| format!("not a path: '{dir}': {e}"))?;
    if whole.parent().is_none() {
        return Err(format!("a drive root is no place for this: '{dir}'"));
    }
    Ok(whole.components().collect())
}

/// The key below `HKEY_CURRENT_USER` that `root` names (`HKCU:\Software`, as PowerShell writes it):
/// never another hive.
fn registry_root(root: &str) -> Result<String, String> {
    let root = root.trim_end_matches('\\');
    [r"HKCU:\", r"Registry::HKEY_CURRENT_USER\"]
        .iter()
        .find_map(|hive| {
            let head = root.get(..hive.len())?;
            head.eq_ignore_ascii_case(hive).then(|| &root[hive.len()..])
        })
        .filter(|key| !key.is_empty() && !key.contains('"'))
        .map(str::to_owned)
        .ok_or_else(|| format!("not a key below HKCU: '{root}'"))
}

fn same(a: &Path, b: &Path) -> bool {
    let fold = |p: &Path| p.to_string_lossy().trim_end_matches('\\').to_lowercase();
    fold(a) == fold(b)
}

/// Where the install goes: the option, else the `TAKT_*` variable (`env`), else the folder of the
/// user (`folder`).
fn places(
    options: &Options,
    env: &dyn Fn(&str) -> Option<OsString>,
    folder: &dyn Fn(Folder) -> Option<PathBuf>,
) -> Result<Places, String> {
    let setting = |given: &Option<String>, name: &str| {
        given.clone().or_else(|| {
            env(name)
                .filter(|v| !v.is_empty())
                .map(|v| v.to_string_lossy().into_owned())
        })
    };
    let chosen = |given: &Option<String>, name: &str, default: Option<&PathBuf>| {
        let dir = setting(given, name)
            .or_else(|| default.map(|d| d.to_string_lossy().into_owned()))
            .ok_or_else(|| format!("this account has no folder for {name}: name one"))?;
        place(&dir)
    };
    let own = |dir: &Path, default: Option<&PathBuf>| default.is_some_and(|d| same(dir, d));

    let local = folder(Folder::LocalAppData).map(|d| d.join(r"takt\bin"));
    let install = chosen(&options.install, "TAKT_INSTALL_DIR", local.as_ref())?;
    let programs = folder(Folder::Programs);
    let start_menu = chosen(
        &options.start_menu,
        "TAKT_START_MENU_DIR",
        programs.as_ref(),
    )?;
    let users_desktop = folder(Folder::Desktop);
    let desktop = if options.desktop_shortcut {
        Some(chosen(
            &options.desktop,
            "TAKT_DESKTOP_DIR",
            users_desktop.as_ref(),
        )?)
    } else {
        None
    };
    let software = match setting(&options.registry_root, "TAKT_REGISTRY_ROOT") {
        Some(root) => registry_root(&root)?,
        None => "Software".to_owned(),
    };
    Ok(Places {
        own_start_menu: own(&start_menu, programs.as_ref()),
        own_desktop: desktop
            .as_deref()
            .is_some_and(|d| own(d, users_desktop.as_ref())),
        install,
        start_menu,
        desktop,
        software,
    })
}

/// Whether `dir` holds a takt install: the player (also a `.new`/`.old` left by a cut short
/// install), or the `VERSION` and `uninstall.ps1` of an earlier one.
fn is_installation(dir: &Path) -> bool {
    ["", ".new", ".old"]
        .iter()
        .any(|suffix| dir.join(format!("{PROGRAM}{suffix}")).is_file())
        || (dir.join("uninstall.ps1").is_file() && dir.join("VERSION").is_file())
}

/// `appkit-install` takes a lone `VERSION` for an install; a folder that holds something else than
/// takt is refused here, its `README.md` would be replaced.
fn check_target(dir: &Path) -> Result<(), String> {
    let holds_something = || fs::read_dir(dir).map_or(true, |mut items| items.next().is_some());
    if dir.is_dir() && !is_installation(dir) && holds_something() {
        return Err(format!(
            "{} holds files but no takt install: nothing was installed; use an empty folder (--install-dir) or none",
            dir.display()
        ));
    }
    Ok(())
}

/// Whether Windows holds the program `path` open: one that runs cannot be opened for writing (a
/// sharing violation). Nothing is written.
fn in_use(path: &Path) -> bool {
    /// `ERROR_SHARING_VIOLATION`.
    const SHARING_VIOLATION: i32 = 32;
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .is_err_and(|e| e.raw_os_error() == Some(SHARING_VIOLATION))
}

/// Installs the release in `payload_dir` into `places`, all or nothing. Returns the lines to print.
fn install_files(
    product: &Product,
    payload_dir: &Path,
    places: &Places,
    system: &mut dyn System,
) -> Result<Vec<String>, String> {
    if same(payload_dir, &places.install) {
        return Err(format!(
            "this is the player that is installed in {}: run --install from the unpacked zip",
            places.install.display()
        ));
    }
    let payload = appkit_install::read_payload(product, payload_dir)?;
    check_target(&places.install)?;
    // The old files are moved to `.old`: a player an earlier install moved there and that still
    // runs is in the way.
    let old = places.install.join(format!("{PROGRAM}.old"));
    if in_use(&old) {
        return Err(format!(
            "a player runs from {}, which an earlier install left: close it and run this again; nothing was changed",
            old.display()
        ));
    }
    let running = in_use(&places.install.join(PROGRAM));
    let mut said = appkit_install::install(product, &payload, places, system)?.said;
    let script = crate::old_script::remove(&places.install);
    for file in script.removed {
        said.push(format!(
            "removed {file} (the player removes itself: Settings > Apps)"
        ));
    }
    said.extend(script.kept);
    said.push(format!(
        "installed takt {} to {}",
        payload.version,
        places.install.display()
    ));
    if running {
        said.push(
            "the player that runs goes on with the old program until you close it".to_owned(),
        );
    }
    Ok(said)
}

/// `takt-player --install`; `args` are the arguments after it. The payload is the unpacked release
/// this program lies in.
pub fn run(args: impl IntoIterator<Item = String>) -> ExitCode {
    let fail = |why: &str| {
        eprintln!("takt-player --install: {why}");
        crate::startlog::report(&format!("--install: {why}"));
    };
    let options = match parse(args) {
        Ok(options) => options,
        Err(why) => {
            fail(&format!("{why}\n{USAGE}"));
            return ExitCode::from(2);
        }
    };
    match install(&options) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(why) => {
            fail(&why);
            ExitCode::FAILURE
        }
    }
}

fn install(options: &Options) -> Result<Vec<String>, String> {
    if let Some(why) = appkit_install::session_problem() {
        return Err(why);
    }
    if !options.allow_elevated && install_sys::elevated() {
        return Err(
            "do not run this elevated: it installs for one user (--allow-elevated for a build machine)"
                .to_owned(),
        );
    }
    let payload = match &options.payload {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .ok_or("where is this program? name the unpacked zip with --payload")?,
    };
    let places = places(
        options,
        &|name| std::env::var_os(name),
        &install_sys::folder,
    )?;
    let product = if options.with_libmpv {
        &WITH_LIBMPV
    } else {
        &PRODUCT
    };
    install_files(product, &payload, &places, &mut Native)
}

#[cfg(test)]
mod tests {
    use super::*;
    use appkit_install::{Entry, Shortcut};
    use std::collections::HashMap;
    use std::io;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    /// A folder of one test, removed with it.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "takt-install-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn put(&self, rel: &str, text: &str) {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn names(&self, rel: &str) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.0.join(rel))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The shell of Windows ends the whole process (`0xc0000409` in `ucrtbase.dll`) when
    /// several threads of it write or read shortcuts at once, each in an apartment of its own.
    /// The player does that from one thread only; the tests take turns.
    static SHELL: Mutex<()> = Mutex::new(());

    fn shell() -> MutexGuard<'static, ()> {
        SHELL.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stands in for the system: shortcuts are real files in the folder of the test, the entry of
    /// Settings > Apps is only remembered. No test writes the registry.
    #[derive(Default)]
    struct StandIn(HashMap<String, Entry>);

    impl System for StandIn {
        fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
            fs::rename(from, to)
        }
        fn write_shortcut(&mut self, link: &Path, shortcut: &Shortcut) -> Result<(), String> {
            let _turn = shell();
            Native.write_shortcut(link, shortcut)
        }
        fn read_entry(&mut self, key: &str) -> Option<Entry> {
            self.0.get(key).cloned()
        }
        fn write_entry(&mut self, key: &str, entry: &Entry) -> Result<(), String> {
            self.0.insert(key.to_owned(), entry.clone());
            Ok(())
        }
        fn remove_entry(&mut self, key: &str) -> Result<(), String> {
            self.0.remove(key);
            Ok(())
        }
    }

    fn release() -> Scratch {
        let dir = Scratch::new();
        for name in [PROGRAM, "LICENSE", "README.md"] {
            dir.put(name, "new");
        }
        dir.put("VERSION", "1.2.3+0123456\n");
        dir
    }

    fn test_places(root: &Scratch, desktop: bool) -> Places {
        let at = |name: &str| Some(root.0.join(name).display().to_string());
        let options = Options {
            install: at("app"),
            start_menu: at("menu"),
            desktop: at("desk"),
            desktop_shortcut: desktop,
            registry_root: Some(r"HKCU:\Software\takt-test".to_owned()),
            ..Options::default()
        };
        places(&options, &|_| None, &|_| None).unwrap()
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|&a| a.to_owned()).collect()
    }

    #[test]
    fn the_usage_names_the_variables_and_the_default_places() {
        let asked = std::cell::RefCell::new(Vec::new());
        let options = Options {
            desktop_shortcut: true,
            ..Options::default()
        };
        let found = places(
            &options,
            &|name| {
                asked.borrow_mut().push(name.to_owned());
                None
            },
            &|_| Some(PathBuf::from(r"C:\u")),
        )
        .unwrap();
        let asked = asked.into_inner();
        assert_eq!(asked.len(), 4, "{asked:?}");
        for name in asked {
            assert!(USAGE.contains(&name), "{name}: {USAGE}");
        }
        let install = found.install.strip_prefix(r"C:\u").unwrap();
        let install = format!(r"%LOCALAPPDATA%\{}", install.display());
        assert!(USAGE.contains(&install), "{install}: {USAGE}");
        let software = format!(r"HKCU:\{}", found.software);
        assert!(USAGE.contains(&software), "{software}: {USAGE}");
    }

    #[test]
    fn the_products_fit_together() {
        assert_eq!(PRODUCT.check(), Ok(()));
        assert_eq!(WITH_LIBMPV.check(), Ok(()));
    }

    #[test]
    fn an_install_puts_the_files_the_shortcuts_and_the_entry_in_place() {
        let (payload, root) = (release(), Scratch::new());
        let places = test_places(&root, true);
        let mut system = StandIn::default();
        let said = install_files(&PRODUCT, &payload.0, &places, &mut system).unwrap();
        assert_eq!(
            root.names("app"),
            ["LICENSE", "README.md", "VERSION", PROGRAM]
        );
        let app = places.install.join(PROGRAM);
        for dir in ["menu", "desk"] {
            // The shell answers with the long form of a temp folder that is named in 8.3 form.
            let link = root.0.join(dir).join("Takt.lnk");
            let target = {
                let _turn = shell();
                appkit_install::shortcut_target(&link).unwrap()
            };
            assert_eq!(
                fs::canonicalize(target).unwrap(),
                fs::canonicalize(&app).unwrap()
            );
        }
        let entry =
            &system.0[r"Software\takt-test\Microsoft\Windows\CurrentVersion\Uninstall\takt"];
        let text = |name: &str| &entry.texts.iter().find(|(n, _)| n == name).unwrap().1;
        assert_eq!(text("DisplayName"), "Takt");
        assert_eq!(text("DisplayVersion"), "1.2.3+0123456");
        assert_eq!(
            *text("UninstallString"),
            format!(
                "\"{}\" --uninstall --start-menu-dir \"{}\" --desktop-dir \"{}\" --registry-root \"HKCU:\\Software\\takt-test\"",
                app.display(),
                root.0.join("menu").display(),
                root.0.join("desk").display()
            )
        );
        assert!(
            said.iter()
                .any(|l| l.starts_with("installed takt 1.2.3+0123456 to ")),
            "{said:?}"
        );
    }

    /// Threads that come and go, as those of the test harness do, each writing and reading
    /// shortcuts. Without the turns this ends the test process in many runs.
    #[test]
    fn shortcuts_written_from_many_threads_take_turns() {
        for _ in 0..12 {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    std::thread::spawn(|| {
                        let (payload, root) = (release(), Scratch::new());
                        let places = test_places(&root, true);
                        install_files(&PRODUCT, &payload.0, &places, &mut StandIn::default())
                            .unwrap();
                        let _turn = shell();
                        let link = root.0.join("menu/Takt.lnk");
                        assert!(appkit_install::shortcut_target(&link).is_some());
                    })
                })
                .collect();
            for thread in threads {
                thread.join().unwrap();
            }
        }
    }

    #[test]
    fn without_the_flag_there_is_no_desktop_shortcut() {
        let (payload, root) = (release(), Scratch::new());
        let places = test_places(&root, false);
        install_files(&PRODUCT, &payload.0, &places, &mut StandIn::default()).unwrap();
        assert!(root.0.join("menu/Takt.lnk").is_file());
        assert!(!root.0.join("desk").exists());
    }

    /// The zip of an earlier build, or a file somebody put beside the player.
    #[test]
    fn a_release_holds_no_script_and_no_library() {
        for extra in ["install.ps1", LIBMPV, "evil.dll"] {
            let (payload, root) = (release(), Scratch::new());
            payload.put(extra, "x");
            let places = test_places(&root, false);
            let why =
                install_files(&PRODUCT, &payload.0, &places, &mut StandIn::default()).unwrap_err();
            assert!(why.contains(&format!("holds '{extra}'")), "{why}");
            assert!(!places.install.exists());
        }
    }

    #[test]
    fn libmpv_comes_with_the_player_that_links_it_and_goes_with_the_next_that_does_not() {
        let root = Scratch::new();
        let places = test_places(&root, false);
        let without = release();
        let why =
            install_files(&WITH_LIBMPV, &without.0, &places, &mut StandIn::default()).unwrap_err();
        assert!(why.contains(LIBMPV), "{why}");
        assert!(!places.install.exists());

        let with = release();
        for text in ["first", "second"] {
            with.put(LIBMPV, text);
            install_files(&WITH_LIBMPV, &with.0, &places, &mut StandIn::default()).unwrap();
            assert_eq!(
                fs::read_to_string(places.install.join(LIBMPV)).unwrap(),
                text
            );
        }
        assert_eq!(
            root.names("app"),
            ["LICENSE", "README.md", "VERSION", LIBMPV, PROGRAM]
        );

        root.put("app/libmpv-2.dll.old", "held then");
        install_files(&PRODUCT, &without.0, &places, &mut StandIn::default()).unwrap();
        assert_eq!(
            root.names("app"),
            ["LICENSE", "README.md", "VERSION", PROGRAM]
        );
    }

    #[test]
    fn a_folder_of_somebody_else_is_left_alone() {
        for file in ["notes.txt", "VERSION"] {
            let (payload, root) = (release(), Scratch::new());
            root.put(&format!("app/{file}"), "mine");
            let places = test_places(&root, false);
            let mut system = StandIn::default();
            let why = install_files(&PRODUCT, &payload.0, &places, &mut system).unwrap_err();
            assert!(why.contains("no takt install"), "{why}");
            assert_eq!(root.names("app"), [file]);
            assert!(system.0.is_empty());
        }
    }

    #[test]
    fn a_script_no_install_had_stays_and_is_named() {
        let (payload, root) = (release(), Scratch::new());
        root.put("app/VERSION", "1.0.0\n");
        root.put("app/uninstall.ps1", "mine");
        let places = test_places(&root, false);
        let said = install_files(&PRODUCT, &payload.0, &places, &mut StandIn::default()).unwrap();
        assert!(places.install.join("uninstall.ps1").is_file());
        assert!(
            said.iter()
                .any(|l| l.starts_with("kept ") && l.contains("uninstall.ps1")),
            "{said:?}"
        );
    }

    #[test]
    fn the_installed_player_does_not_install_itself() {
        let root = Scratch::new();
        root.put("app/takt-player.exe", "x");
        let places = test_places(&root, false);
        let why = install_files(
            &PRODUCT,
            &places.install.clone(),
            &places,
            &mut StandIn::default(),
        )
        .unwrap_err();
        assert!(why.contains("from the unpacked zip"), "{why}");
    }

    /// A handle that shares nothing is what a running program looks like to a writer.
    #[test]
    fn a_player_that_runs_is_named_and_one_from_an_old_file_ends_the_install() {
        use std::os::windows::fs::OpenOptionsExt as _;
        /// `FILE_SHARE_READ | FILE_SHARE_DELETE`: it may be read and renamed, as a program that runs.
        const LIKE_A_PROGRAM: u32 = 0x1 | 0x4;
        let hold = |path: PathBuf| {
            fs::OpenOptions::new()
                .read(true)
                .share_mode(LIKE_A_PROGRAM)
                .open(path)
                .unwrap()
        };
        let (payload, root) = (release(), Scratch::new());
        root.put("app/takt-player.exe", "old");
        let places = test_places(&root, false);
        let held = hold(places.install.join(PROGRAM));
        let said = install_files(&PRODUCT, &payload.0, &places, &mut StandIn::default()).unwrap();
        assert!(
            said.iter().any(|l| l.contains("until you close it")),
            "{said:?}"
        );
        drop(held);

        root.put("app/takt-player.exe.old", "older");
        root.put("app/takt-player.exe", "old");
        let _held = hold(places.install.join("takt-player.exe.old"));
        let why =
            install_files(&PRODUCT, &payload.0, &places, &mut StandIn::default()).unwrap_err();
        assert!(why.contains("nothing was changed"), "{why}");
        assert_eq!(
            fs::read_to_string(places.install.join(PROGRAM)).unwrap(),
            "old"
        );
    }

    #[test]
    fn the_places_are_the_option_then_the_variable_then_the_user() {
        let user = |folder: Folder| {
            Some(PathBuf::from(match folder {
                Folder::LocalAppData => r"C:\u\local",
                Folder::Programs => r"C:\u\menu",
                Folder::Desktop => r"C:\u\desk",
            }))
        };
        let shortcut = Options {
            desktop_shortcut: true,
            ..Options::default()
        };
        let own = places(&shortcut, &|_| None, &user).unwrap();
        assert_eq!(own.install, Path::new(r"C:\u\local\takt\bin"));
        assert_eq!(own.software, "Software");
        // The user's own places are not in the command of the entry.
        assert_eq!(
            own.uninstall_command(&PRODUCT).unwrap(),
            r#""C:\u\local\takt\bin\takt-player.exe" --uninstall"#
        );

        let env = |name: &str| (name == "TAKT_INSTALL_DIR").then(|| OsString::from(r"D:\env\"));
        assert_eq!(
            places(&shortcut, &env, &user).unwrap().install,
            Path::new(r"D:\env")
        );
        let given = Options {
            install: Some(r"D:\given".to_owned()),
            ..Options::default()
        };
        assert_eq!(
            places(&given, &env, &user).unwrap().install,
            Path::new(r"D:\given")
        );
    }

    #[test]
    fn a_place_or_a_key_that_is_none_is_refused() {
        for dir in [r"rel\ative", r"C:\", "C:\\a\"b"] {
            assert!(place(dir).is_err(), "{dir}");
        }
        for root in [r"HKLM:\Software\x", r"HKCU:\", "Software"] {
            assert!(registry_root(root).is_err(), "{root}");
        }
        assert_eq!(
            registry_root(r"hkcu:\Software\x\"),
            Ok(r"Software\x".to_owned())
        );
    }

    #[test]
    fn the_command_line_is_read_whole() {
        let options = parse(words(&[
            "--desktop-shortcut",
            "--install-dir",
            r"C:\x",
            "--with-libmpv",
        ]))
        .unwrap();
        assert!(options.desktop_shortcut && options.with_libmpv && !options.allow_elevated);
        assert_eq!(options.install.as_deref(), Some(r"C:\x"));
        for wrong in [&["film.mkv"][..], &["--payload"], &["--payload", ""]] {
            assert!(parse(words(wrong)).is_err(), "{wrong:?}");
        }
    }
}
