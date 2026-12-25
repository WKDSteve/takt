# Takt (rolling build)

The newest green commit of `main`, for looking at the state of the work: not a release, not signed,
replaced after every green CI run. The player is in Phase 0: a window with the moving test picture of
the NullBackend, the diagnostic overlay (F3) and the sound path.

**This build plays no media files.** It is built without libmpv, and libmpv is not part of this zip.
The player does play files, with sound, when it is built from a checkout with libmpv:

1. Get the source (<https://github.com/WKDSteve/takt>) and a libmpv development archive, and set
   `TAKT_LIBMPV_DIR` to its folder as `docs/BUILD.md` describes.
2. `scripts\build-install.ps1` builds and installs that player the same way this zip does.

The install puts `libmpv-2.dll` next to the installed `takt-player.exe`; nothing has to be on the `PATH`.

For private machines only: not for a managed work machine.

## Install

1. Download `takt-windows-x86_64.zip` and `SHA256SUMS` in your browser and compare the checksum:
   `(Get-FileHash takt-windows-x86_64.zip -Algorithm SHA256).Hash.ToLower()` must be the one in that file.
2. Unpack the zip in Explorer into a new, empty folder.
3. In a normal (not elevated) PowerShell in that folder: `.\takt-player.exe --install | Out-Host`
   (add `--desktop-shortcut` before the `|` for a link on the desktop; the pipe only makes PowerShell wait).

It installs for the current user into `%LOCALAPPDATA%\takt\bin`, makes the Start menu entry
"Takt" and an entry in *Settings > Apps*, whose version is `<version>+<short commit>`. No
administrator rights. Windows (SmartScreen) may ask before the first start, which is the install: the
program is unsigned ("More info", then "Run anyway").

## Remove

*Settings > Apps > Takt > Uninstall*: the player removes its own install
(`takt-player.exe --uninstall`). It asks first, in a window; no PowerShell and no console window
opens. In a terminal `takt-player.exe --uninstall --yes` in `%LOCALAPPDATA%\takt\bin` does the same without asking.
The `uninstall.ps1` an earlier version put there goes with the next install; one you changed stays.

Windows does not let a running program delete its own file, so *Settings > Apps* moves
`takt-player.exe` into your folder for temporary files (`%TEMP%\takt-player-removed-<number>.exe`)
and leaves it there. Nothing starts it; delete it when you like, or let the cleanup of Windows take it.

## Keys

Space play/pause, arrows jump 5 s, Home to the start, a click on the timeline jumps there, 9/0
quieter/louder, m mute, > and < next and previous entry, F8 the playlist, ? all keys, F3
diagnostics, F4 save them, Escape quits. Drop files or folders on the window to play them (Shift
appends); in this build without libmpv every entry plays as the test picture.

License: GPL-3.0-or-later (`LICENSE`). Source: <https://github.com/WKDSteve/takt>.
