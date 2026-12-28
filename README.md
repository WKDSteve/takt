![takt](assets/icons/takt/png/takt-128.png)

# Takt

[![wkd](https://img.shields.io/badge/wkd-family-c6ff3d)](https://wkdsteve.github.io/wkd/apps/takt/)

Ein Medienplayer in Rust, der zu einem Live-Studio, einem Video-Editor und später einer Digital Audio Workstation ausgebaut werden soll, alle auf einem gemeinsamen Kern aus Dekodierung, GPU-Compositing und Audio-Verarbeitung.

*Takt* heißt hier beides: der musikalische Takt und der Taktgeber. Die Master-Clock, nach der sich Bild und Ton richten, ist der technisch zentrale Teil.

> **Status (2026-11-14): Alpha, Phase 0.** Das Fundament steht: `takt-core`, `takt-clock`, `takt-backend`, `takt-audio` (wartefreier Ring, Ausgabe über `cpal`, die die Audio-Master-Uhr stellt) und `takt-player` mit einem Fenster (egui über wgpu: Play/Pause, Zeitleiste, Lautstärke, Playlist, Diagnose-Overlay; `--headless` für die Messschleife), CI grün auf Windows, Linux und macOS. In einem Build mit libmpv (`TAKT_LIBMPV_DIR`, [docs/BUILD.md](docs/BUILD.md)) spielt der Player Dateien mit Ton über das `MpvBackend`: Drag & Drop oder `takt-player film.mkv`, Sprünge, Untertitel- und Tonspur per Taste. Der Rolling-Build `latest` ist ohne libmpv gebaut und zeigt nur das Testbild; das bleibt vorerst so (entschieden am 2026-11-14: libmpv kommt nicht ins Zip, Dateien spielt der Build aus dem Checkout); die vier Wochen Alltagsnutzung vor Gate 0 haben noch nicht begonnen. Details: [docs/PHASE-0.md](docs/PHASE-0.md).

> **Eigene Pipeline, erste Bausteine (2026-11-17, vorgezogen vor Gate 0):** `takt-ipc` ist das Muster für alle Hilfsprozesse (anonymes Shared Memory mit wartefreiem Ring für die Daten, Pipe mit versioniertem Protokoll für die Steuerung, Watchdog, Byte-Limits, Ende mit dem Elternprozess). `takt-demux` setzt darauf auf: libavformat (FFmpeg 9.0, LGPL, dynamisch gelinkt) läuft nur im Hilfsprozess `takt-demux-helper`, der Hauptprozess bekommt Stream-Tabelle und Pakete mit exakten `Timestamp`s und prüft alles, was von dort kommt. `takt-decode` ist der Software-Pfad dazu: H.264, HEVC und VP9 mit den Decodern von libavcodec, AV1 mit dav1d, ebenfalls nur in einem Hilfsprozess (`takt-decode-helper`); die Bilder landen in einem `FramePool` fester Größe, und ein leerer Pool ist ein Messwert, kein Anlass zum Nachallozieren. Der Player hat damit ein zweites Backend neben libmpv (`SoftwareBackend`), zur Laufzeit umschaltbar mit `F6` bzw. dem Knopf in der Leiste oder ab Start mit `TAKT_PIPELINE=own`: das Bild und den Ton einer Spur, vorerst ohne Untertitel. Gegen libmpv gemessen (gleiche Datei, gleicher Zeitstempel): mindestens 55,9 dB PSNR in 8 bit, 51,8 dB in 10 bit ([docs/reviews/phase-1.md](docs/reviews/phase-1.md)).

> **Das Bild auf der GPU (2026-11-17):** `takt-gpu` ist der Render-Code des Players als eigenes Crate, mit der Naht zum Decoder: ein `GpuFrame` ist eine Textur im VRAM (unter Windows importiert über wgpu-hal, ohne Kopie durch den Systemspeicher) oder, als Fallback, ein Frame im Systemspeicher. Ein Shader für alle Formate rechnet BT.601, BT.709 und BT.2020 um und bildet HDR (PQ, HLG) mit der Kurve aus BT.2390 auf SDR ab; ein Compositor legt mehrere Lagen übereinander. Geprüft gegen Referenzbilder und, für den Import, gegen den Kopierweg (gleiche Prüfsumme). Details: [docs/GPU.md](docs/GPU.md).

**English.** Takt is a media player written in Rust that is to become a live studio, a video editor and later an audio workstation, all on one core for decoding, the picture on the GPU and the sound. Built with libmpv, the player already plays video files with sound: open them by drag and drop or from the command line, seek, switch subtitle and audio tracks, keep a playlist. Its own pipeline is under way: demuxing and decoding run in separate helper processes, and the GPU composites the picture and maps HDR to SDR. An early alpha; the documentation is in German.

## Dokumentation und Planung

| Was | Wo |
|---|---|
| Konzept (Zielbild, Nicht-Ziele, Architektur, Entscheidungen) | Vault [`tasks-vault/takt/KONZEPT.md`](https://github.com/WKDSteve/tasks-vault/blob/main/takt/KONZEPT.md) (privat) |
| Threads, Uhren und Invarianten | [docs/THREADS-UND-UHREN.md](docs/THREADS-UND-UHREN.md) |
| Phase 0 und ihr Review | [docs/PHASE-0.md](docs/PHASE-0.md), [docs/reviews/](docs/reviews/) |
| Welche Programme takt startet (mit libmpv keins zum Abspielen; die eigene Pipeline je Datei einen Hilfsprozess für den Demuxer, einen für den Decoder und bei einer Tonspur einen für den Ton; der Schnitt `ffprobe` und `ffmpeg`) und unter welchen Regeln | [docs/PROCESSES.md](docs/PROCESSES.md) |
| Aufnahmen verlustfrei zurechtschneiden und exportieren (`i`, `o`, `e`) | [docs/SCHNITT.md](docs/SCHNITT.md) |
| Fuzzing der Leseseite der Hilfsprozess-Protokolle (Demuxer, Decoder, KI-Dienste) | [fuzz/README.md](fuzz/README.md) |
| Protokoll der KI-Dienste (Hilfsprozesse der Zone 3; gebaut ist der Rahmen mit einem Dienst ohne Modell, `takt-player --ai-null`) | [docs/AI-PROTOCOL.md](docs/AI-PROTOCOL.md) |
| Bauen mit libmpv und FFmpeg | [docs/BUILD.md](docs/BUILD.md) |
| Ein Video an einer Stelle öffnen (`takt-player --start=05:12 film.mkv` oder `"film.mkv#t=312"`) und Kapitel aus einer Datei daneben | [docs/KAPITEL.md](docs/KAPITEL.md) |
| takt aus einer anderen App öffnen, auch im Fenster, das schon offen ist (`--reuse-window`) | [docs/AUFRUF.md](docs/AUFRUF.md) |
| Tasten und Maus des Players (`?` im Fenster, `takt-player --keys`) | [docs/KEYS.md](docs/KEYS.md) |
| Den neuesten grünen Stand installieren (Windows, Pre-release `latest`, nicht signiert): `takt-windows-x86_64.zip` und `SHA256SUMS` von der Release-Seite im Browser laden; Prüfsumme vergleichen: `(Get-FileHash .\takt-windows-x86_64.zip -Algorithm SHA256).Hash.ToLower()`; das Zip im Explorer in einen neuen, leeren Ordner entpacken und dort in einer normalen PowerShell `.\takt-player.exe --install \| Out-Host` aufrufen (mit `--desktop-shortcut` auch eine Verknüpfung auf dem Desktop). Der Player installiert sich selbst: Startmenü „Takt“, Eintrag unter *Einstellungen > Apps*. **Dieses Zip spielt keine Dateien:** es ist ohne libmpv gebaut und zeigt nur das Testbild | [Releases](https://github.com/WKDSteve/takt/releases/tag/latest) |
| Den neuesten grünen Stand installieren (Linux x86_64 und macOS Apple silicon, Pre-release `latest`, nicht signiert): `gh release download latest -R WKDSteve/takt -D takt-dl -p 'takt-linux-x86_64.tar.gz' -p SHA256SUMS` (macOS: `takt-macos-aarch64.tar.gz`); Prüfsumme gegen `SHA256SUMS`; `mkdir takt-latest && tar -xzf takt-dl/takt-linux-x86_64.tar.gz -C takt-latest && takt-latest/install.sh` (installiert nach `~/.local/bin/takt-player`, unter Linux mit Menüeintrag; entfernen mit `~/.local/share/takt/uninstall.sh`). Auch dieses Archiv spielt keine Dateien (ohne libmpv gebaut). Das macOS-Archiv wird gebaut, aber nie auf einem echten Mac gestartet; `latest` wandert nur weiter, wenn die Builds für Windows, Linux und macOS alle gelingen (Ausnahme: hat GitHub keinen Mac für den Job, geht der Stand ohne macOS-Datei hinaus und die Seite sagt es) | [Releases](https://github.com/WKDSteve/takt/releases/tag/latest), [scripts/install.sh](scripts/install.sh) |
| Bauen und für den eigenen Benutzer installieren (Windows, ohne Setup, nach `%LOCALAPPDATA%\takt\bin`): `scripts\build-install.ps1 [-BuildOnly] [-DesktopShortcut]` (derselbe Installer wie im Zip); entfernen: *Einstellungen > Apps > Takt* (der Player entfernt seine Installation selbst, `takt-player.exe --uninstall`, mit Rückfrage in einem Fenster, ohne PowerShell und ohne Konsolenfenster) oder im Terminal `scripts\uninstall.ps1`, das denselben Aufruf startet. **So spielt der Player Dateien:** vorher `TAKT_LIBMPV_DIR` auf ein libmpv-Entwicklerarchiv setzen ([docs/BUILD.md](docs/BUILD.md)); `build-install.ps1` legt dann `libmpv-2.dll` neben die installierte `takt-player.exe` (ein Update ersetzt sie, die Deinstallation entfernt sie), der `PATH` ist dafür nicht nötig. Startet der Player nicht, steht der Grund in `%TEMP%\takt-player.log` | [scripts/](scripts/) |
| Planung: Plan mit Etappen und Gates, Tasks, offene Entscheidungen | Vault [`tasks-vault/takt/`](https://github.com/WKDSteve/tasks-vault/tree/main/takt) (privat) |

## Plattformen

| Plattform | Stand |
|---|---|
| Windows | Hauptentwicklung, getestet |
| Linux | CI baut und testet, der Link-Test gegen die libmpv aus `apt` läuft dort (Ubuntu); der Rolling-Build liefert `takt-linux-x86_64.tar.gz` mit `install.sh`; nativer Test auf echter Hardware geplant |
| macOS | **ungetestet** — CI baut und testet, aber es gibt kein Testgerät und keine macOS-spezifischen Backends; der Rolling-Build liefert `takt-macos-aarch64.tar.gz` (nur gebaut, nie gestartet; schlägt dieser Build fehl, wandert der Rolling-Build nicht weiter; hat GitHub keinen Mac für ihn, fehlt nur diese Datei) |

---

## Die Idee

Player, Live-Studio und Video-Editor machen im Kern dasselbe mit Bild und Ton — sie unterscheiden sich nur im Zeitverhalten. Takt teilt deshalb die **Bausteine**, nicht den Scheduler: eine Dekodier- und Compositing-Schicht, darüber vier Modi mit je eigenem Zeitmodell.

| Modus | Taktquelle | Bei Überlast |
|---|---|---|
| Player | Audio-Clock, an Display-Refresh angeglichen | Frame verwerfen |
| Studio | Wall-Clock | Frame verwerfen |
| Editor | Timeline-Position | warten, Qualität vor Tempo |
| DAW | Audio-Callback | darf nicht auftreten |

Die App startet schlank im Player-Modus und fährt die schweren Subsysteme erst hoch, wenn ein anderer Modus aktiviert wird.

## Nicht-Ziele

Kein Nachbau von VLC, OBS, Cubase, GIMP oder Krita. KI-Modelle erst spät (Whisper-Untertitel nach Gate 0, weitere ab Phase 3), immer in einem eigenen Prozess. Keine Mobilplattformen. Keine eigenen Codecs. Kein VST2. Die vollständige Liste steht im Konzept.

## Zeithorizont

Ein Projekt über vier bis acht Jahre, neben einer Vollzeitstelle. Die Aufwandsschätzung pro Ausbaustufe steht im Konzept und wird bewusst nicht schöngerechnet.

## Lizenz

Takt verwendet eine Lizenz-Topologie statt einer einzelnen Lizenz:

| Zone | Bereich | Lizenz |
|---|---|---|
| 1 | Wiederverwendbare Kern-Crates, dazu `takt-ipc` (das Protokoll der Hilfsprozesse, damit auch ein Zone-3-Prozess es linken kann) und `takt-ai` (das Protokoll der KI-Dienste, aus demselben Grund) | `Apache-2.0 OR MIT` |
| 2 | Anwendungen und Medien-Pipeline | `GPL-3.0-or-later` |
| 3 | Isolierte Hilfsprozesse (VST3-Bridge, GPL-Encoder, KI-Dienste) | eigene Lizenz je Prozess |

GPLv3 ist in Zone 2 die *ermöglichende*, nicht die einschränkende Wahl: sie schaltet VST3, x264/x265 und Qt frei, ohne Verträge oder Registrierung.

Jede Datei trägt eine `SPDX-License-Identifier`-Kopfzeile, jedes Crate ein eigenes `license`-Feld. Ausgenommen sind unveränderte Kopien aus appkit unter `scripts/` (MIT); für den Prüfer auf Steuerzeichen steht das in [scripts/check-control-chars.LICENSE.txt](scripts/check-control-chars.LICENSE.txt). Die vollständigen Lizenztexte liegen unter [LICENSES/](LICENSES/).

## Mitwirken

Beiträge unter [Developer Certificate of Origin](LICENSES/DCO.txt) — siehe [CONTRIBUTING.md](CONTRIBUTING.md).

<!-- connections:begin (written by the app-icons tool of the workshop; change integrations.json there, not this block) -->
## Connections

![takt: what it uses and what uses it](assets/graphs/takt.png)

**Uses**

- [streamtap](https://github.com/WKDSteve/streamtap): takt documents a protocol for external sources (`docs/SOURCES.md`) that providers such as streamtap are to deliver through. ([picture](assets/graphs/pair/takt--streamtap.png))

**Used by**

- [hub-desktop](https://github.com/WKDSteve/hub-desktop): hub-desktop lists takt as a tile. ([picture](assets/graphs/pair/hub-desktop--takt.png))
<!-- connections:end -->

## Kanäle

Der rollende Build hat einen Kanal, `latest`: der neueste Commit von `main` mit grüner CI, nach jedem grünen
CI-Lauf neu gebaut und nur vorwärts. Releases (`vX.Y.Z`) sind getrennt. Die eingeschalteten Kanäle stehen in der
Zeile `channels:` des `prepare`-Schritts in `.github/workflows/rolling.yml`; `nightly` (die Spitze von `main`) und
`stable` (ein `latest`, das 14 Tage oben stand) sind nicht eingeschaltet.
