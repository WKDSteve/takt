# Review Phase 1 — Eigene Pipeline

*Angelegt 2026-11-16, vor Beginn der Phase. Phase 1 beginnt nach Gate 0 (die vier Wochen Alltagsnutzung
starten am 2027-01-04); bis dahin hält dieses Dokument fest, woran die Phase gemessen wird und was sie aus
Phase 0 mitnimmt. Es wird während der Phase fortgeschrieben, nicht erst am Ende geschrieben. Die ersten
Bausteine der Pipeline sind am 2026-11-17 vorgezogen worden (Entscheidung des Autors): `takt-ipc` und
`takt-demux` stehen, ihr Stand ist unten unter Sicherheit und Entscheidungen eingetragen; am selben Tag kam
`takt-decode` dazu, der Software-Pfad als zweites Backend des Players neben libmpv.*

Wie jedes Review beantwortet es drei Fragen: Was hat die Architektur gelernt? Wo liegen jetzt die
Performance-Grenzen? Welche Angriffsfläche ist neu entstanden? Dazu kommt die Gate-Frage der Phase.

---

## Table of content

  - [Gate 1](#gate-1)
  - [Ausgangslage aus Phase 0](#ausgangslage-aus-phase-0)
  - [Performance](#performance)
    - [Software-Decoder durch die Prozessgrenze](#software-decoder-durch-die-prozessgrenze)
    - [Bildgleichheit gegen libmpv](#bildgleichheit-gegen-libmpv)
    - [HDR10 gegen mpv (2026-12-23)](#hdr10-gegen-mpv-2026-12-23)
    - [Zero-Copy-Spike (2026-11-17)](#zero-copy-spike-2026-11-17)
    - [Zero-Copy unter Linux (2026-12-29)](#zero-copy-unter-linux-2026-12-29)
    - [Compositing in takt-gpu (2026-11-17)](#compositing-in-takt-gpu-2026-11-17)
    - [A/V-Versatz der eigenen Pipeline (2026-12-24)](#av-versatz-der-eigenen-pipeline-2026-12-24)
    - [Timing und CPU-Last der eigenen Pipeline (2026-12-25)](#timing-und-cpu-last-der-eigenen-pipeline-2026-12-25)
  - [Sicherheit und Angriffsflaeche](#sicherheit-und-angriffsflaeche)
    - [Stand Hilfsprozesse und Demuxer](#stand-hilfsprozesse-und-demuxer)
    - [Stand Software-Decoder](#stand-software-decoder)
    - [Fuzzing der Leseseite](#fuzzing-der-leseseite)
    - [Stand takt-gpu](#stand-takt-gpu)
    - [Offen](#offen)
  - [Was in dieser Phase entschieden wurde](#was-in-dieser-phase-entschieden-wurde)

---

## Gate 1

> **Frame-Timing und CPU-Last messbar auf mpv-Niveau?** Wenn nach acht Monaten nicht: beim libmpv-Backend
> bleiben und darauf weiterbauen. Kein Gesichtsverlust; der Trait war genau dafür da. (KONZEPT, Roadmap mit Gates)

„mpv-Niveau“ braucht Zahlen, bevor die eigene Pipeline die erste Zeile Bild liefert, sonst wird das Kriterium
nachträglich an das Ergebnis angepasst. **Entschieden am 2026-11-16** (Auswahl des Autors, der Vorschlag dieses
Dokuments unverändert):

| Größe | Messweg | Bestanden, wenn |
|---|---|---|
| Präsentationsfehler, Mittel und p99 | `scripts/ab-measure.py`, dieselbe Quelle je Pfad, fünf Minuten, ruhige Maschine | eigene Pipeline höchstens 1 ms über dem `MpvBackend` (Mittel und p99) |
| Wiederholte und verworfene Frames je Minute | wie oben | nicht mehr als das `MpvBackend`; „wiederholt“ innerhalb von 2/min am Erwartungswert |
| CPU-Last des Prozesses über einen Film | Overlay `process` (bzw. ein kopfloser Lauf) gegen `mpv --hwdec=auto` auf demselben Bildschirm | höchstens 1,2-fach von mpv, je Datei: 1080p H.264, 4K60 HEVC 10 bit, 4K60 AV1 |
| Dasselbe auf dem alten Testgerät | Software-Pfad, 1080p H.264 | läuft ohne verworfene Frames (der Fallback muss tragen) |
| Xruns | Overlay `xruns`, fünf Minuten unter Nebenlast | 0, wie in Phase 0 seit `99152fc` |

Die Toleranz von 1,2 bei der CPU-Last ist bewusst kein „gleich gut“: mpv ist seit Jahren auf genau diese Zahl
optimiert, und der Gewinn der eigenen Pipeline liegt woanders (Zero-Copy in `takt-gpu`, eine Uhr für Studio und
Editor). Ein Faktor über 1,2 hieße aber, dass Zero-Copy nicht greift, und genau das soll das Gate fangen.

Stichtag: acht Monate nach dem Start der Phase. Die Antwort kommt mit Datum in das KONZEPT unter „Getroffene
Entscheidungen“ (`takt/review-phase-1`).

---

## Ausgangslage aus Phase 0

Belegt in `docs/reviews/phase-0.md`; das sind die Zahlen, gegen die die eigene Pipeline antritt.

* **Scheduler von Takt** (NullBackend, kopflos, 60 Hz simuliert, 2026-11-14): Fehler im Mittel 4,1 bis 4,2 ms,
  p99 unter 8,4 ms bei 23,976, 25 und 50 fps, die Theorie für „jedes Frame an die nächste Bildwiederholung“.
* **MpvBackend** (kopflos, Vorlauf eine halbe Periode): 4,2 bis 5,0 ms im Mittel; bei 60 fps auf 60 Hz verwirft
  es 13 bis 17 Frames je Minute (Phasenwanderung; der Fall für `display-resample`, Spike
  `takt/spike-display-resample-av-sync`).
* **Audio-Callback**: p99,99 unter 192 µs bei 10 ms Periode. Füll-Thread und kopflose Präsentationsschleife
  fordern seit `99152fc` und `810fc33` Echtzeit an; unter 82 bis 100 % Nebenlast danach 0 Xruns und 0 verpasste
  Refreshes in fünf Minuten.
* **Nicht gemessen**: CPU-Last über einen ganzen Film, Startzeit, mpv selbst auf einem echten Bildschirm (dritte
  Zeilengruppe des A/B-Protokolls), A/V-Versatz von Hand. Diese Lücken sind die Messlatte des Gates; wer sie zuerst
  füllt, füllt sie für beide Pfade.

Mitgenommen aus den offenen Punkten von Phase 0:

1. Vulkan Video ist nicht universell (macOS: VideoToolbox); die Backend-Abstraktion in `takt-decode` bleibt.
2. Der Software-Pfad kommt zuerst: Fallback, altes Testgerät, Korrektheitsreferenz für den Hardware-Pfad.
3. Zero-Copy wird gemessen, nicht behauptet (CPU-Last 4K60 AV1 gegen `mpv --hwdec=auto`, siehe Gate).
4. Der Decoder-Thread der eigenen Pipeline übernimmt die Echtzeitpriorität des Füll-Threads; der Füllstand des
   Rings steht schon im Overlay.
5. Jeder neue `unsafe`-Block (FFI zu libavformat, dav1d, Vulkan Video) mit `// SAFETY:` und in einem benannten
   FFI-Modul, wie `apps/takt-player/src/mpv/ffi.rs`.
6. 4K braucht die GPU-Fläche: mpvs Render-API oder gleich die eigene Pipeline.

---

## Performance

*Wird während der Phase gefüllt.* Erwartete Messtabellen, Spalten wie im A/B-Protokoll von Phase 0
(Datum, Hardware, Quelle, Pfad, Anzeige, Mittel, p99, wiederholt/min, erwartet/min, verworfen/min) und dazu:

| Datum | Hardware | Datei | Pfad | CPU-Last (Mittel, p99) | GPU-Last | RAM | Kopien je Frame |
|---|---|---|---|---|---|---|---|

**Demuxer durch die Prozessgrenze** (`cargo run --release -p takt-demux --example demux-speed -- <Datei>`; die
Zeit läuft vom ersten Paket bis zum Dateiende, die Datei liegt im Cache des Systems, der Leser verwirft die
Pakete):

| Datum | Hardware | Datei | Pakete | Bytes | Zeit | Durchsatz |
|---|---|---|---|---|---|---|
| 2026-11-17 | STEVESPC (i5-12400F), Windows 11, FFmpeg 9.0 (BtbN, LGPL) | 60 s Testbild 1080p60, MPEG-2 mit 60 Mbit/s und PCM in Matroska (414 MiB, mit ffmpeg erzeugt) | 6413 | 433 578 231 | 197 bis 258 ms (drei Läufe) | 1,6 bis 2,1 GiB/s, 25 000 bis 32 000 Pakete/s |

Die Datei braucht zum Abspielen 7 MiB/s: Ring und die zwei Kopien je Paket (in den Ring, aus dem Ring) sind
nicht der Engpass der Pipeline. Nicht gemessen: die Latenz eines einzelnen Pakets bei leerem Ring (abgefragt
wird mit Pausen bis 1 ms) und die CPU-Last des wartenden Hilfsprozesses.

### Software-Decoder durch die Prozessgrenze

*Stand 2026-11-17, `takt-decode` (`takt/takt-decode-software-pfad`).* Der Software-Pfad dekodiert H.264, HEVC und
VP9 mit den Decodern von libavcodec und AV1 mit dav1d, im Hilfsprozess `takt-decode-helper`; die Bilder kommen über den
Ring und landen in einem `takt_core::FramePool`. **Die Bilder sind Byte für Byte die, die das Programm `ffmpeg`
derselben FFmpeg aus derselben Datei dekodiert** (`h264_hevc_and_av1_decode_to_the_bytes_ffmpeg_decodes`: sechs Clips,
H.264 und HEVC mit B-Frames, AV1, VP9, HEVC und AV1 in 10 bit mit ungerader Chroma-Größe, je 50 Bilder; dasselbe als NV12
und P010 in `the_same_pictures_arrive_as_nv12_and_p010`).

Durchsatz, frei laufend (`cargo run --release -p takt-decode --example decode-speed -- <Datei>`; die Zeit läuft vom
Start beider Hilfsprozesse bis zum letzten Bild, der Leser verwirft die Bilder sofort; drei Läufe; STEVESPC,
i5-12400F mit 6 Kernen und 12 Threads, Windows 11, FFmpeg 9.0 von BtbN (LGPL), Clips mit ffmpeg aus `testsrc2`
erzeugt):

| Datum | Datei | Decoder | Bilder/s | je Bild aus dem Ring | je Bild in den Pool | Anteil beider Kopien an der Laufzeit des lesenden Threads |
|---|---|---|---|---|---|---|
| 2026-11-17 | 1080p60 H.264 8 bit, 20 s (x264 veryfast, 3,0 MiB je Bild) | `h264` | 678 bis 733 | 0,72 bis 0,78 ms | 0,45 bis 0,53 ms | 86 bis 89 % |
| 2026-11-17 | 4K60 HEVC 10 bit, 10 s (x265 ultrafast, 23,7 MiB je Bild) | `hevc` | 104 bis 110 | 4,6 bis 4,9 ms | 3,7 bis 4,0 ms | 93 % |
| 2026-11-17 | 4K60 AV1 8 bit, 10 s (SVT-AV1, 11,9 MiB je Bild) | `libdav1d` | 116 bis 130 | 2,4 ms | 1,6 bis 1,7 ms | 48 bis 53 % |

Mit verschachteltem Chroma (NV12, P010; das Verschachteln geschieht in der zweiten Kopie) dieselben Größenordnungen:
679, 109 und 116 Bilder/s.

Was die Zahlen sagen:

* **Der Software-Pfad schafft 4K60 auf dieser Maschine**, mit dem 1,7- bis 2-Fachen der Echtzeit, 1080p60 mit dem
  Elffachen. Das ist der Durchsatz der ganzen Strecke (Demuxer, zwei Prozessgrenzen, Decoder), nicht die Last beim
  Abspielen.
* **Die Kopie ist nicht umsonst.** Die Entscheidung für den Hilfsprozess nannte als Preis „eine Kopie je Frame“.
  Gemessen waren es drei: eine im Hilfsprozess (aus dem Puffer des Decoders in den Ring) und zwei im Hauptprozess
  (aus dem Ring in einen Puffer, weil auf den geteilten Speicher nie eine Referenz zeigt, und von dort Zeile für
  Zeile in das Frame des Pools, dessen Zeilen anders ausgerichtet sind). Im Hauptprozess kosteten sie bei 4K60 HEVC
  10 bit zusammen 8,5 ms je Bild, also bei 60 Bildern/s rund einen halben Kern nur fürs Kopieren, und frei laufend
  war der kopierende Thread der Engpass, nicht der Decoder. Bei 1080p waren es 1,2 ms je Bild.
* Die zweite Kopie im Hauptprozess ist seit 2026-12-22 weg (nächster Abschnitt). Ob der Hilfsprozess für 4K bleibt,
  entscheidet erst die Messung des Gates (CPU-Last über einen Film gegen `mpv`); der Hardware-Pfad geht diesen Weg
  ohnehin nicht.

**Eine Kopie statt zwei im Hauptprozess (2026-12-22, `takt/takt-decode-eine-kopie-je-bild-sparen`).** Das Ende des
Records wird einmal herauskopiert und geprüft, dann gehen die Zeilen der Ebenen aus dem Ring direkt in das Frame
(`RingReader::peek`, `Intake::accept`). Gemessen mit `decode-speed` auf **STEVESPC** (i5-12400F, Windows 11,
FFmpeg 9.0 von BtbN, LGPL); vorher ist `a2b8e71`, nachher `22fcb30`. Beide Programme liefen im Wechsel, drei Runden,
**unter fremder Last** (andere Builds auf demselben Rechner, CPU vor und nach der Messung bei 99 bis 100 %): die
Werte vergleichen vorher mit nachher, nicht mit der Tabelle vom 2026-11-17. Neue Clips aus `testsrc2` (1080p60
H.264, 20 s, x264 veryfast; 4K60 HEVC 10 bit, 10 s, x265 ultrafast).

| Datei | Layout | Kopieren je Bild vorher (Ring + Pool) | nachher | Bilder/s vorher | nachher |
|---|---|---|---|---|---|
| 1080p60 H.264 8 bit | planar | 1,14 bis 1,28 ms | 0,59 bis 0,68 ms | 626 bis 705 | 609 bis 983 |
| 1080p60 H.264 8 bit | NV12 | 1,17 bis 1,37 ms | 0,65 bis 0,73 ms | 667 bis 769 | 842 bis 1006 |
| 4K60 HEVC 10 bit | planar | 9,5 bis 10,5 ms | 5,3 bis 5,6 ms | 92 bis 102 | 151 bis 171 |
| 4K60 HEVC 10 bit | P010 | 9,7 bis 10,5 ms | 5,5 bis 6,7 ms | 92 bis 100 | 117 bis 168 |

Das Kopieren kostet im Hauptprozess also gut 40 % weniger; bei 4K60 10 bit und 60 Bildern/s ist es unter dieser Last
rund ein Drittel eines Kerns statt knapp zwei Drittel. Der Durchsatz streut unter der fremden Last stärker als die
Kopierzeit (eine Runde 1080p planar war nachher nicht schneller), in allen anderen Paaren ist er höher. Nicht
gemessen: dasselbe auf der ruhigen Maschine.

**Pool-Erschöpfung ist ein Messwert.** Der Pool wächst nie: Sind alle Frames ausgegeben, bleibt das nächste Bild im
Ring, `Decoder::try_next` meldet `PoolExhausted`, und `DecodeStats::pool_exhausted` zählt den Stau (einmal je Stau,
nicht je Nachfrage). Der Hilfsprozess findet den Ring voll und nimmt keine Pakete mehr an, das Paket-Fenster des
Hauptprozesses läuft voll, und der Demuxer liest nicht weiter: der Stau reicht von selbst bis zur Quelle zurück.
Gemessen mit einem Verbraucher, der jedes Bild 20 ms hält (1080p60 H.264, Pool von 4 Frames, `decode-speed --pool 4
--hold-ms 20`): 1200 Bilder in 7,07 s (170 Bilder/s, was vier Frames in 20 ms hergeben), **783-mal Pool leer, ein
Pool über den ganzen Lauf, kein Bild verloren, kein Fehler**. Als Test:
`an_empty_pool_stalls_the_decoder_and_nothing_is_lost_or_allocated` (Pool von zwei Frames: alle 50 Bilder kommen in
der richtigen Reihenfolge durch dieselben zwei Speicherbereiche) und `a_backend_whose_frames_are_held_stalls_and_counts_it`. Im Player steht der
Zähler in der Quellzeile des Overlays (`pool empty Nx`).

**Im Fenster** (Rauchtest, kein Messlauf: Debug-Build, 6 s je Datei, `TAKT_PIPELINE=own takt-player --seconds 6
<Datei>`, 60 Hz, derselbe Rechner): 1080p60 H.264 läuft über die eigene Pipeline als NV12 durch die Lage von
`takt-gpu` (345 Bilder gezeigt, 4 wiederholt, 5 verworfen, mittlerer Präsentationsfehler 0,66 ms, Pool nie leer).
4K60 HEVC 10 bit kommt als P010 an und wird gezeigt, hält im Debug-Build aber die 60 Bilder/s nicht (332 gezeigt,
19 verworfen, 15 wiederholt; die Kopien kosten dort 13,6 ms je Bild, im Release-Build 8,5 ms). Ein Messlauf mit
Release-Build, fünf Minuten und dem Vergleich gegen `mpv` steht aus (`takt/eigene-pipeline-timing-und-cpu-last-messen`),
ebenso die Abnahme von Hand (`takt/abnahme-runde-takt-in-der-echten-app-im-browser-und-an`). Dass eine Datei im echten
Fenster über die eigene Pipeline spielt und der Knopf der Leiste zu libmpv und zurück wechselt, prüft seither das
Sheet `takt.own-pipeline-window` (`TESTS/sheets`, nicht in der CI).

Nicht gemessen: die CPU-Last des ganzen Prozessbaums beim Abspielen gegen `mpv` (die Zeile des Gates), das alte
Testgerät, Linux, das Frame-Timing des Fensters mit der eigenen Pipeline (`scripts/ab-measure.py` kennt sie noch
nicht), die Latenz eines Bildes bei leerem Ring (abgefragt wird mit Pausen bis 1 ms).

### Bildgleichheit gegen libmpv

libmpv ist das Referenz-Orakel (`takt-backend`). `apps/takt-player/src/compare.rs` vergleicht, was beide Backends
zum selben Zeitstempel zeigen: libmpv wird angehalten und springt exakt auf die Zeit eines Bildes; seine Position
muss genau diese Zeit sein, und das Bild, das es dann zeigt, wird mit dem Bild verglichen, das die eigene Pipeline
mit genau dieser Zeit stempelt. (Im laufenden Abspielen stempelt das `MpvBackend` ein Bild mit der Position von mpv
beim Rendern; auf einer belasteten Maschine ist das gelegentlich die Zeit eines Nachbarn, deshalb der Weg über den
Sprung.) Die beiden geben nicht dieselben Bytes heraus: die eigene Pipeline das Y'CbCr des Decoders, mpv ein fertiges
R'G'B'-Bild (`rgb0`, von seinem Software-Renderer umgerechnet). Der Test rechnet das dekodierte Bild als BT.709 im
begrenzten Wertebereich mit interpoliertem Chroma um und misst den Abstand als PSNR über R', G' und B' aller Pixel.

Gemessen am 2026-11-17 (Windows 11, FFmpeg 9.0 LGPL von BtbN, mpv 0.41.0-dev von shinchiro, Build 20261111), je
Datei 18 der 50 Bilder (jedes dritte und das letzte), fünf Läufe mit denselben Werten bis auf ±0,1 dB:

| Datei (`scripts/make-decode-clips.py`) | Decoder | niedrigster PSNR | mittlerer PSNR |
|---|---|---|---|
| `decode-h264.mp4`, 160x90, 8 bit, B-Frames | `h264` | 55,98 dB | 56,23 dB |
| `decode-hevc.mp4`, 160x90, 8 bit, B-Frames | `hevc` | 55,94 dB | 56,07 dB |
| `decode-av1.mkv`, 160x90, 8 bit | `libdav1d` | 56,01 dB | 56,18 dB |
| `decode-hevc-10bit.mp4`, 130x74, 10 bit | `hevc` | 51,79 dB | 52,00 dB |
| `decode-av1-10bit.mkv`, 130x74, 10 bit | `libdav1d` | 51,94 dB | 52,12 dB |
| `decode-vp9.webm`, 160x90, 8 bit (seit VP9 auf der Liste steht) | `vp9` | 56,13 dB | 56,31 dB |

Zum Vergleich, mit demselben Maß (`a_picture_one_frame_off_or_of_the_wrong_matrix_fails_the_threshold`): das Bild
neben dem richtigen hat 21,7 dB (die Clips bewegen sich), das richtige Bild mit der Matrix von BT.601 gelesen
28,9 dB.

**Die Schwelle** (`MIN_PSNR_DB`, `MIN_PSNR_DB_10BIT`): **45 dB in 8 bit, 42 dB in 10 bit.** Sie liegt 10 dB unter
dem Gemessenen (Luft für einen anderen Build von mpv oder FFmpeg, für andere Rundung und anderes Chroma-Upsampling)
und 13 dB über dem nächsten Fehlerbild (falsche Matrix); ein Bild daneben oder ein vertauschter Kanal liegt 20 dB
darunter. Der Rest zu „gleich“ ist kein Decoder-Unterschied (die dekodierten Bytes sind die von FFmpeg, siehe oben),
sondern die Umrechnung: mpv interpoliert Chroma anders als die Referenz hier, und bei 10 bit bringt es die Werte mit
einem Dither-Muster auf 8 bit, das die Referenz nicht nachahmt. In der CI läuft der Vergleich im Job „libmpv gelinkt
(Windows, Archiv gepinnt)“, der dafür auch das FFmpeg-Archiv lädt.

Nicht verglichen: HDR über das `MpvBackend` (es schneidet bei Weiß ab, `takt-gpu` bildet ab; gegen den Tone-Mapper
von mpv selbst siehe [HDR10 gegen mpv](#hdr10-gegen-mpv-2026-12-23)), 4:4:4, echte Filme, Linux (die libmpv der Distribution lädt eine GPL-FFmpeg; zwei FFmpeg in einem Lauf
sind dort ABI-Glück, `docs/BUILD.md`).

### HDR10 gegen mpv (2026-12-23)

Eine HDR10-Datei durch die ganze eigene Pipeline (Container, Decoder, Tonemapping auf der GPU) gegen das Bild, das mpv
0.41 daraus macht (`takt/takt-gpu-hdr-metadaten-und-chroma-lage`, Test `an_hdr10_file_comes_out_as_mpv_shows_it` in
`apps/takt-player/src/compare.rs`). Die Datei (`scripts/make-hdr-clip.py`, 160x96, HEVC verlustlos) zeigt Farbbalken bei
203 und bei 1000 nits und einen Graukeil bis 2000 nits; sie nennt ein Mastering-Display von 0,005 bis 4000 nits, MaxCLL
2000, MaxFALL 400 und Chroma oben links. Das Bild von mpv liegt im Repository (`scripts/mpv-reference.py`:
`--vo=gpu-next --tone-mapping=bt.2390 --tone-mapping-param=0.5`, Ziel BT.709 mit 203 nits und Gamma 2,4).

| mpv | takt-gpu |
|---|---|
| ![HDR10-Testbild, wie mpv es zeigt](images/hdr10-mpv.png) | ![HDR10-Testbild, wie takt-gpu es zeigt](images/hdr10-takt-gpu.png) |

| Band | PSNR | Gegenprobe |
|---|---|---|
| Graukeil bis 2000 nits | 39,6 dB | ohne die Spitze des Stroms (1000 nits) 29,2 dB |
| Farbbalken bei 1000 nits | 41,5 dB | Chroma links statt oben links 34,6 dB |
| Farbbalken bei 203 nits | 24,9 dB | nur berichtet, siehe unten |

Gemessen auf WARP; eine RTX 4070 SUPER weicht um höchstens 0,3 dB ab. Der Test verlangt 38 dB in den ersten beiden
Bändern und weniger bei jeder Gegenprobe. Der Rest im Keil ist der Schwarzpunkt: mpv bildet auf ein Display mit Kontrast
1000:1 ab und liegt im Dunkeln bis zu vier Stufen tiefer.

Drei Befunde, die den Vergleich bestimmen:

- **Das Knie**: libplacebo setzt das Knie der Kurve mit einem Parameter, dessen Vorgabe 1,0 ist; BT.2390 hat es bei
  1,5 · Weiß − 0,5, das ist der Wert 0,5. Mit der Vorgabe ist mpv in den Mitten bis zu 27 Stufen dunkler. Verglichen
  wird mit dem Wert der Norm.
- **Die Spitze**: mpv nimmt die Spitze des Mastering-Displays (4000), nicht MaxCLL (2000), wenn es das Bild nicht
  selbst ausmisst. Die Werte im Keil passen nur zu 4000. `takt-gpu` hält es seitdem ebenso.
- **Gesättigte Farben**: bei 203 nits ist Weiß gleich, reines Grün, Cyan und Blau sind in mpv bis zu 38 Stufen heller
  (255 statt 220). mpv legt die Kurve auf die Intensität der Farbe, `takt-gpu` auf die größte Komponente
  ([GPU.md](../GPU.md)): der Farbton bleibt, helle gesättigte Farben werden etwas dunkler. Das ist eine Frage des
  Verfahrens, nicht der Metadaten.

### Zero-Copy-Spike (2026-11-17)

Vor der ersten Zeile der eigenen Pipeline vermessen (`takt/spike-zero-copy-decoder-gpu-import`, Prototyp
`tools/zero-copy-spike/`, Bericht im Vault unter `takt/ROADMAP/reports/2026-11-17_spike-zero-copy.md`): wgpu 27.0.1
nimmt die D3D12-Textur des Hardware-Decoders über wgpu-hal (`dx12::Device::texture_from_raw`,
`Device::create_texture_from_hal`) als `NV12`- bzw. `P010`-Textur an. Das Bild ist byte-gleich zum CPU-Kopierweg
desselben Prototyps (Prüfsummen des zurückgelesenen Ziels).

Die Zahlen sind die eines Prototyps, nicht die der Pipeline: 30 s je Lauf statt eines Films, zwei Durchgänge, kein
p99, kein RAM; ohne Ton, Uhr, Untertitel und Farbmanagement. CPU-Last in Prozent eines Kerns (Prozesszeit über die
Laufzeit, für mpv genauso gemessen), Fenster 1280x720 mit vsync auf demselben Bildschirm. Hardware: i5-12400F,
RTX 4070 SUPER (Treiber 610.88), Windows 11, FFmpeg 9.0.2, mpv 0.41.0-dev.

| Datum | Datei | Pfad | CPU-Last (Mittel) | GPU-Last | Kopien je Frame |
|---|---|---|---|---|---|
| 2026-11-17 | 4K60 AV1 8 bit | Prototyp, D3D12VA direkt | 8,1 % | 13 % | 0 |
| 2026-11-17 | 4K60 AV1 8 bit | Prototyp, D3D11VA mit geteilter Textur | 8,6 % | 24 % | 1 (GPU) |
| 2026-11-17 | 4K60 AV1 8 bit | Prototyp, CPU-Kopierweg (hwdownload) | 29,2 %, hält 60 fps nicht | 42 % | 2 CPU, 2 GPU |
| 2026-11-17 | 4K60 AV1 8 bit | `mpv --hwdec=auto` (d3d11va) | 13,9 % | nicht erfasst | 0 |
| 2026-11-17 | 4K60 HEVC 10 bit | Prototyp, D3D12VA direkt | 9,0 % | 22 % | 0 |
| 2026-11-17 | 4K60 HEVC 10 bit | Prototyp, D3D11VA mit geteilter Textur | 8,8 % | 27 % | 1 (GPU) |
| 2026-11-17 | 4K60 HEVC 10 bit | Prototyp, CPU-Kopierweg (hwdownload) | 48,2 %, hält 60 fps nicht | 46 % | 2 CPU, 2 GPU |
| 2026-11-17 | 4K60 HEVC 10 bit | `mpv --hwdec=auto` (d3d11va) | 16,2 % | 40 % | 0 |
| 2026-11-17 | 4K60 HEVC 10 bit | `mpv --hwdec=auto-copy` | 68,1 % | 40 % | CPU-Kopie |

Was das für das Gate heißt: Der Importweg verbraucht das Budget von „höchstens 1,2-fach von mpv“ nicht (der
Prototyp liegt beim 0,5- bis 0,7-fachen, mit viel weniger Arbeit als ein Player), und der CPU-Umweg kostet das
Drei- bis Fünffache und schafft 4K60 nicht mehr in Echtzeit. Die Messlatte des Gates bleibt die ganze Pipeline
über einen Film.

Nicht gemessen: Linux, Vulkan (auch Vulkan Video), macOS, Intel- und AMD-Grafik, Frame-Timing, 1080p H.264. Linux mit
Intel-Grafik ist seit dem 2026-12-29 gemessen, siehe [unten](#zero-copy-unter-linux-2026-12-29).
Nebenbefund: D3D12VA von FFmpeg 9.0.2 scheitert auf dieser Maschine an `hevc_nvenc`-Material in 3840x2160
(`hardware accelerator failed to decode picture`), D3D11VA spielt dieselbe Datei.

### Zero-Copy unter Linux (2026-12-29)

`takt/spike-zero-copy-linux-vulkan-import`, Prototyp [`tools/zero-copy-spike-linux/`](../../tools/zero-copy-spike-linux/README.md):
dasselbe wgpu nimmt auf Vulkan ein mit VA-API dekodiertes Bild ohne Kopie an. Die DMA-BUFs der Decoder-Oberfläche
werden mit `ash` auf dem Gerät von wgpu zu einem `VkImage` mit DRM-Modifier, das `vulkan::Device::texture_from_raw`
einhüllt; die Extensions dafür kommen über `open_with_callback` dazu. Das Bild ist byte-gleich zum CPU-Kopierweg,
verglichen für jedes von mindestens 300 Bildern: H.264 und HEVC 8 bit in 3840x2160, 1920x1080 und 1366x766. Der
Validation-Layer (1.3.275, mit Synchronisationsprüfung) meldet über 120 Bilder je Clip nichts; dieser alte Layer braucht
dafür den Stellvertreter für den Treiber aus `compat/` (README des Prototyps), sonst stürzt er ab.

Hardware: i5-6400T (4 Kerne), Intel HD Graphics 530, Mesa 25.2.8 (ANV), iHD 24.1.0, FFmpeg 9.0.2. 1200 Bilder je Lauf,
drei verschränkte Durchgänge, Median (kleinster bis größter Wert). CPU-Last in Prozent eines Kerns über die ganze
Prozesszeit, kopflos. Der Desktop lief weiter und brauchte daneben 25 bis 87 % eines Kerns.

| Datei | Pfad | CPU-Last bei 60 fps | Bildzeit bei 60 fps, p50 / p99 | Höchste Rate |
|---|---|---|---|---|
| 4K H.264 | Prototyp, ohne Kopie | 12,8 % (12,5 bis 13,0) | 9,7 / 14,4 ms | 116 fps (116 bis 117) |
| 4K H.264 | Prototyp, CPU-Kopierweg | 72,6 % (72,3 bis 73,3), hält 60 fps nicht | 50,4 / 59,1 ms | 19,5 fps (19,4 bis 19,7) |
| 4K H.264 | `ffmpeg`, nur dekodieren | 9,6 % (9,6 bis 9,7) | | 208 fps (206 bis 208) |
| 4K HEVC | Prototyp, ohne Kopie | 12,6 % (12,4 bis 12,9) | 5,4 / 12,8 ms | 116 fps (113 bis 116) |
| 4K HEVC | Prototyp, CPU-Kopierweg | 71,9 % (71,7 bis 71,9), hält 60 fps nicht | 52,2 / 62,5 ms | 19,4 fps (19,2 bis 19,4) |
| 4K HEVC | `ffmpeg`, nur dekodieren | 9,2 % (9,1 bis 9,4) | | 159 fps (158 bis 160) |
| 1080p H.264 | Prototyp, ohne Kopie | 10,2 % (10,1 bis 10,3) | 2,8 / 7,1 ms | 470 fps (464 bis 471) |
| 1080p H.264 | Prototyp, CPU-Kopierweg | 55,5 % (55,3 bis 56,3) | 15,0 / 23,0 ms | 69 fps (69 bis 70) |
| 1080p H.264 | `ffmpeg`, nur dekodieren | 7,3 % (6,9 bis 7,4) | | 642 fps (638 bis 646) |
| 1080p HEVC | Prototyp, ohne Kopie | 10,0 % (10,0 bis 10,5) | 2,9 / 7,1 ms | 398 fps (396 bis 401) |
| 1080p HEVC | Prototyp, CPU-Kopierweg | 56,5 % (55,9 bis 56,7) | 12,9 / 20,3 ms | 72 fps (70 bis 73) |
| 1080p HEVC | `ffmpeg`, nur dekodieren | 6,9 % (6,7 bis 7,0) | | 550 fps (546 bis 551) |

Was der Import in `takt-gpu` beachten muss, am Gerät geprüft:

- **Auf den Decoder muss jemand warten.** Vulkan tut es hier nicht von selbst: ohne Wartepunkt waren bei 4K H.264 299 von
  300 Bildern falsch. Es genügt `vaSyncSurface` oder, ohne den Thread anzuhalten, der Zaun des DMA-BUF als Semaphor.
  `av_hwframe_map` ruft `vaSyncSurface` selbst; wer die Importe je Oberfläche behält, ruft es nicht mehr je Bild.
- **Der Übergang aus `VK_IMAGE_LAYOUT_UNDEFINED`**, den wgpu bei importierten Texturen macht, hat den Inhalt hier nie
  verändert (Modifier `Y_TILED`, ohne Kompression). Zugesichert ist das nicht. Der Prototyp lässt wgpu den Übergang
  machen, bevor der Decoder schreibt, und holt und gibt die Bilder danach mit eigenen Barrieren
  (`VK_QUEUE_FAMILY_FOREIGN_EXT`).
- **Rohe Befehle gehören in einen eigenen Encoder.** wgpu-core 27 zeichnet die Befehle eines Encoders erst in `finish`
  auf, `as_hal_mut` sofort: eine Barriere hinter dem Zeichnen landet sonst davor.
- **Je Ebene ein Bild** (`R8Unorm`, `Rg8Unorm`) statt eines `NV12`-Bilds: es geht auch mit getrennten Objekten (ANV
  bietet `DISJOINT` für DRM-Modifier nicht an), und der Layer beanstandet beim `NV12`-Bild die Formate der Ebenen.

Nicht gemessen: Vulkan Video (der Treiber hat es nicht), mpv (nicht installiert), AMD, der Kerneltreiber `xe`, 10 bit,
komprimierte Modifier, ein Fenster.

### Compositing in takt-gpu (2026-11-17)

`takt/takt-gpu-compositing-farbraum-tonemapping`: der Render-Code des Players ist das Crate `takt-gpu`
([GPU.md](../GPU.md)), mit einem Compositor für mehrere Lagen. Gemessen mit
`cargo run --release -p takt-gpu --example composite-bench`: 4K-Quellen in ein 4K-Ziel (`Rgba8Unorm`), jede
Video-Lage mit einem neuen Bild je Durchlauf aus einem Ring von drei, 30 s je Lauf (1800 Bilder). Die vier Lagen:
NV12 BT.709 flächig, P010 BT.2020 PQ mit Tonemapping flächig bei halber Deckkraft, NV12 als Bild im Bild, eine
RGBA-Grafik mit Alpha flächig; bei 8 und 16 Lagen wiederholt. „Importiert“ heißt: jedes Bild ist eine Textur, die
ein D3D11-Gerät geschrieben hat und die über wgpu-hal importiert ist (der Weg eines Hardware-Decoders, ohne
Decoder). Gemessen wird der Compositor, kein Decoder.

Kopflos ist alle 1/60 s ein Bild fällig; verspätet ist es, wenn die GPU es nicht fertig hat, bevor das nächste
fällig ist. Mit Fenster (1280x720, vsync, auf dem 60-Hz-Bildschirm) ist ein Bild verspätet, wenn seit dem vorigen
mehr als anderthalb Bildperioden vergangen sind. „GPU-Zeit“ ist die Zeit von der Einreichung bis die GPU fertig
ist. Hardware wie beim Spike: i5-12400F, RTX 4070 SUPER (Treiber 610.88), Windows 11, DX12.

**Die Maschine war nicht ruhig**: während aller Läufe lasteten Builds und Tests anderer Sitzungen die CPU zu 60
bis 100 % aus (Mittel je Lauf in der Spalte), und auf der GPU lag ein `llama-server` mit 9,6 GB VRAM. Der
Messprozess lief deshalb mit der Prioritätsklasse „High“, so wie der Player seinen Render-Thread auf
Echtzeit-Priorität hebt; die letzte Zeile zeigt, was ohne das unter dieser Last passiert.

| Lagen | Quelle | Anzeige | Läufe | Verspätet je Lauf (von 1800) | GPU-Zeit Median | GPU-Zeit p99 | GPU-Zeit max | GPU-Last | CPU der Maschine |
|---|---|---|---|---|---|---|---|---|---|
| 4 | importiert | kopflos | 5 | 0, 0, 1, 0, 0 | 4,0 bis 5,1 ms | 7,8 bis 10,9 ms | 12,9 bis 15,9 ms | 26 bis 30 % | 80 bis 99 % |
| 8 | importiert | kopflos | 1 | 0 | 6,4 ms | 9,9 ms | 11,0 ms | 30 % | 75 % |
| 16 | importiert | kopflos | 1 | 0 | 6,3 ms | 7,4 ms | 9,0 ms | 32 % | 100 % |
| 4 | importiert | Fenster, vsync | 10 | 0, 0, 6, 0, 7, 9, 1, 0, 0, 4 | 5,7 bis 6,1 ms | 8,4 bis 11,8 ms | 9,5 bis 54,5 ms | 27 bis 34 % | 60 bis 96 % |
| 4 | Upload aus dem Systemspeicher | kopflos | 1 | 598 | 3,1 ms | 12,3 ms | 15,1 ms | 22 % | 88 % |
| 4 | importiert, Priorität „Normal“ | kopflos | 3 | 159, 734, 612 | 1,0 bis 5,9 ms | 19,7 bis 50,6 ms | 56,7 bis 156,8 ms | 7 bis 21 % | 99 % |

Zweite Serie am selben Abend mit langen Läufen, nachdem die andere takt-Sitzung ihre Builds angehalten hatte.
Ruhig war die Maschine auch dann nicht: selbst gehostete CI-Runner anderer Repositories, ein `cargo test` und
ein Mobile-Build liefen weiter.

| Lagen | Quelle | Anzeige | Dauer | Priorität | Verspätet | GPU-Zeit Median | GPU-Zeit p99 | GPU-Zeit max | Längster Abstand | CPU der Maschine |
|---|---|---|---|---|---|---|---|---|---|---|
| 4 | importiert | kopflos | 300 s | Normal | 319 von 18 000 (1,8 %) | 4,2 ms | 13,2 ms | 38,2 ms | 53,2 ms | 74 % |
| 4 | importiert | kopflos | 180 s | High | 8 von 10 800 (0,07 %) | 4,1 ms | 10,7 ms | 20,6 ms | 31,6 ms | 88 % |
| 4 | importiert | Fenster, vsync | 300 s | High | 16 von 17 996 (0,09 %) | 6,3 ms | 10,0 ms | 41,3 ms | 53,6 ms | 77 % |

Was die Zahlen sagen:

- **Das Compositing selbst hält 4K60 mit Abstand.** Vier Lagen kosten im Median 4 bis 6 ms GPU-Zeit je Bild, im
  p99 unter 12 ms, bei 16,7 ms Budget; acht und sechzehn Lagen liegen im selben Bereich (die GPU taktet unter
  mehr Last höher, deshalb fällt das p99 mit der Lagenzahl nicht ab). Kopflos war in sieben Läufen mit 4, 8 und
  16 Lagen ein Bild von 12 600 verspätet.
- **Im Fenster gab es in fünf von zehn Läufen einzelne Aussetzer** (1 bis 9 Bilder von 1800, höchstens 0,5 %), in
  zwei Läufen als ein Stillstand von 1,7 und 1,9 s. Die GPU-Zeit je Bild war in diesen Läufen dieselbe wie in den
  anderen; es sind einzelne Ereignisse der Präsentation, nicht die Kosten der Lagen. Was sie auslöst, ist nicht
  belegt (Vermutung: Fenster anderer Sitzungen, die während der Läufe aufgingen und den Fokus nahmen, und die
  Last der Maschine).
- **Der Upload-Weg trägt drei 4K-Video-Lagen bei 60 Hz nicht**: 10,6 ms CPU je Bild für das Kopieren von rund
  50 MB in den Staging-Speicher von wgpu, ein Drittel der Bilder verspätet. Das ist der Fallback für eine Lage
  aus dem Software-Decoder, nicht der Weg für Mehrlagen-4K.
- **Ohne angehobene Priorität** verliert der Prozess unter dieser Last 9 bis 41 % der Bilder, bei einer GPU, die
  kaum zu tun hat: der Zeitplan des Betriebssystems, nicht das Compositing.

Für die Akzeptanz der Task („≥ 4 Lagen bei 4K60 ohne Frame-Drops auf der Entwicklungsmaschine“) heißt das: das
Compositing hat ein Mehrfaches an Reserve, aber „ohne Frame-Drops“ ist auf dieser ausgelasteten Maschine nicht
sauber belegt (kopflos ein verspätetes Bild in 9000 bei vier Lagen, mit Fenster Aussetzer in der Hälfte der
Läufe; in der zweiten Serie über fünf Minuten mit Fenster 16 von 17 996, ohne Stillstand, der längste Abstand
zweier Bilder 54 ms). Eine Wiederholung auf wirklich ruhiger Maschine steht aus: die Last kommt auch von
CI-Runnern und Sitzungen anderer Repositories, die sich aus dieser Arbeit heraus nicht anhalten lassen. Rohdaten: im Vault unter `takt/ROADMAP/reports/2026-11-17_takt-gpu-compositing-messung.md`.

Nicht gemessen: mit echtem Decoder (das Bild entsteht hier vor der Uhr), Vollbild und 4K-Bildschirm (der
Bildschirm hat 1680x1050), Linux, macOS, andere Grafikkarten, mehr als 30 s je Lauf.

### A/V-Versatz der eigenen Pipeline (2026-12-24)

Gemessen ohne Lautsprecher und ohne Bildschirm, im Test
`the_click_is_at_the_output_when_the_clock_shows_its_time` des Players (`cargo test -p takt-demux -p takt-decode
-p takt-player the_click -- --nocapture`, die Zeile `takt-av-sync`). Der Clip
`apps/takt-player/tests/data/sync-flash-click.mkv` (`python scripts/make-sync-clip.py --test-clip`) zeigt zu Beginn
jeder Sekunde ein weißes Bild und spielt einen Klick, sechs Sekunden lang. Statt eines Geräts ruft ein Thread den
echten Callback alle 10 ms und behält, was das Gerät bekäme. Damit steht fest, an welcher Geräteposition jeder Klick
liegt und welche Medienzeit die Uhr dort zeigt.

| Datum | Hardware | Läufe | Ton: Klick gegen Uhr | Bild: Blitz herausgegeben gegen Uhr |
|---|---|---|---|---|
| 2026-12-24 | STEVESPC (i5-12400F), Windows 11, FFmpeg 9.0 (BtbN, LGPL), Debug-Build, CPU daneben ausgelastet | 10 | 60 von 60 Klicks bei 0 µs (Auflösung ein Frame, 21 µs), kein Aussetzer | 54 von 60 Blitzen; Median 14,4 ms vor ihrer Zeit, früheste 16,6 ms davor, späteste 31,0 ms danach, 8 nach ihrer Zeit |

* **Ton.** Der Klick steht genau dann am Ausgang, wenn die Uhr seine Zeit zeigt: Tor, Zeitachse des Rings und
  Start der Uhr fügen keinen Versatz hinzu. Die sechs Klicks eines Laufs liegen gleich, es wandert nichts.
* **Bild.** Das Backend gibt ein Bild bis zu einer halben Bilddauer vor seiner Zeit heraus (bei 30 Bildern je
  Sekunde 16,7 ms; mit bekannter Anzeige höchstens eine halbe Bildwiederholung), damit es die nächste Wiederholung
  trifft; das ist der Vorlauf und kein Versatz. Die acht späten Blitze und
  die sechs fehlenden (als zu spät verworfen) kommen von der Schleife des Tests unter Last, die 1 ms schläft und
  nicht an eine Anzeige gebunden ist.
* **Nicht in der Zahl:** die Latenz, die ein echtes Gerät meldet (die Uhr zieht sie ab, `docs/THREADS-UND-UHREN.md`),
  Wandler und Lautsprecher, der Weg vom herausgegebenen Bild bis zum Licht des Bildschirms, andere Raten als 48 kHz
  (der Resampler gibt ohne Verzögerung aus, belegt im Test `a_sine_comes_out_as_the_same_sine_without_delay` von
  `takt-audio`; durch den Player nicht gemessen) und ein Release-Build. Das Ohr und das Auge dazu sind ein Punkt der Abnahme (`docs/reviews/phase-0.md`,
  „A/V-Sync von Hand“).

Die Messung fand einen Fehler: Wählte der Player die Tonspur erst nach dem Öffnen, hatte der Decoder-Thread bis
dahin schon Tonpakete gelesen und verworfen, und der Film begann mit bis zu 0,3 s Stille. Das Backend dekodiert die
Standardspur jetzt ab dem ersten Paket, wenn der Aufrufer es mit der Datei verlangt (`BackendOptions::sound`).

### Timing und CPU-Last der eigenen Pipeline (2026-12-25)

Kopflos und stumm gemessen, ohne Fenster und ohne Ausgabegerät: `takt-player --headless --own DATEI` spielt eine Datei
über die eigene Pipeline (die `Session` des Fensters mit `takt-demux-helper`, `takt-decode-helper` und
`takt-audio-decode-helper`, der Ton geht in den simulierten Tonweg und stellt die Uhr), `--headless --mpv DATEI`
dieselbe Datei über das `MpvBackend`. `scripts/ab-measure.py --file …` lässt beide mehrmals laufen und schreibt je
Datei und Pfad eine Zeile: der Median der Läufe, dahinter der kleinste und der größte Wert. Wiederholen mit einem
Befehl (Release-Build mit `FFMPEG_DIR` und `TAKT_LIBMPV_DIR`, beide DLL-Ordner im `PATH`, `docs/BUILD.md`):

```sh
python scripts/ab-measure.py --clips <Ordner> --seconds 300 --runs 3 --quiet 10 --raw laeufe.jsonl   # zählt nur Läufe neben weniger als 10 % fremder Last
```

**Diese Zahlen entstanden auf einer voll belegten Maschine und sagen nichts über Gate 1.** STEVESPC (i5-12400F, 6
Kerne, 12 Threads, Windows 11, FFmpeg 9.0 von BtbN, libmpv 0.42) war während aller Läufe zu 79 bis 98 % mit anderer
Arbeit belegt (Spalte „übrige Last“: die Prozessorzeit der ganzen Maschine ohne den gemessenen Prozessbaum). Das Gate
verlangt eine ruhige Maschine und fünf Minuten je Lauf; hier waren es drei Läufe von 30 s. Die Zeilen zeigen, dass der
Messweg steht, und wie sich beide Pfade unter Last verhalten.

Clips aus `scripts/ab-clips.py` (Testbild `testsrc2` und ein Sinuston, je 30 s, 60 Bilder/s, `-g 120`):
1080p H.264 mit libopenh264 (8 Mbit/s), 4K HEVC 10 bit mit hevc_nvenc (20 Mbit/s), 4K AV1 mit SVT-AV1 (12 Mbit/s). Die
Anzeige ist mit 60 Hz simuliert, „erwartet“ ist darum 0. Der Pumpen-Thread läuft
mit Echtzeitpriorität, dem Standard seit diesem Tag.

| Datei | Pfad | Läufe | Mittel | p99 | wiederholt/min | erwartet/min | verworfen/min | CPU Prozessbaum | übrige Last | Nebenlast |
|---|---|---|---|---|---|---|---|---|---|---|
| 1080p60-h264 | eigene Pipeline, kopflos (Uhr simuliert, Schleife mit Echtzeitpriorität) | 3 | 2,75 ms (2,23 bis 3,18) | 4,29 ms (3,71 bis 12,62) | 18,0 (14,0 bis 54,0) | 0,0 | 12,0 (10,0 bis 50,0) | 1,8 % (1,7 bis 1,9) | 98,1 % (98,1 bis 98,3) | keine |
| 1080p60-h264 | MpvBackend, kopflos (Vorlauf 8,33 ms, Schleife mit Echtzeitpriorität) | 3 | 0,33 ms (0,30 bis 0,84) | 2,13 ms (1,70 bis 2,26) | 122,0 (108,0 bis 132,0) | 0,0 | 0,0 | 2,9 % (2,5 bis 5,4) | 97,2 % (94,6 bis 97,5) | keine |
| 2160p60-hevc10 | eigene Pipeline, kopflos (Uhr simuliert, Schleife mit Echtzeitpriorität) | 3 | 19,66 ms (13,14 bis 85,48) | 347,96 ms (111,38 bis 2115,06) | 410,0 (156,0 bis 796,0) | 0,0 | 332,0 (122,0 bis 466,0) | 15,8 % (15,1 bis 16,2) | 84,2 % (83,8 bis 85,0) | keine |
| 2160p60-hevc10 | MpvBackend, kopflos (Vorlauf 8,33 ms, Schleife mit Echtzeitpriorität) | 3 | 7,23 ms (3,59 bis 11,22) | 45,73 ms (34,71 bis 46,74) | 1184,0 (906,0 bis 1192,0) | 0,0 | 0,0 (0,0 bis 164,0) | 20,4 % (19,7 bis 21,0) | 79,6 % (79,0 bis 80,3) | keine |
| 2160p60-av1 | eigene Pipeline, kopflos (Uhr simuliert, Schleife mit Echtzeitpriorität) | 3 | 5,87 ms (1,36 bis 9,13) | 7,54 ms (6,98 bis 10,73) | 40,0 (28,0 bis 56,0) | 0,0 | 40,0 (22,0 bis 50,0) | 7,6 % (7,5 bis 7,6) | 92,4 % (92,4 bis 92,5) | keine |
| 2160p60-av1 | MpvBackend, kopflos (Vorlauf 8,33 ms, Schleife mit Echtzeitpriorität) | 3 | 3,44 ms (3,20 bis 4,44) | 50,63 ms (36,90 bis 66,58) | 1004,0 (962,0 bis 1142,0) | 0,0 | 0,0 (0,0 bis 146,0) | 15,2 % (14,9 bis 15,7) | 84,8 % (84,3 bis 85,1) | keine |

Mit zwölf zusätzlichen Lastprozessen (`--load 12`, einer je logischem Prozessor), die eigene Pipeline einmal mit dem
Pumpen-Thread in normaler Priorität (`TAKT_PUMP_PRIORITY=normal`) und einmal mit Echtzeitpriorität:

| Datei | Pfad | Läufe | Mittel | p99 | wiederholt/min | erwartet/min | verworfen/min | CPU Prozessbaum | übrige Last | Nebenlast |
|---|---|---|---|---|---|---|---|---|---|---|
| 1080p60-h264 | eigene Pipeline, kopflos (Uhr simuliert, Schleife mit Echtzeitpriorität, Pumpe normal) | 3 | 8,52 ms (2,67 bis 9,70) | 43,33 ms (15,10 bis 161,56) | 232,0 (122,0 bis 314,0) | 0,0 | 230,0 (118,0 bis 296,0) | 1,5 % (1,3 bis 1,7) | 98,5 % (98,3 bis 98,7) | 12 Prozesse |
| 1080p60-h264 | eigene Pipeline, kopflos (Uhr simuliert, Schleife mit Echtzeitpriorität, Pumpe Echtzeit) | 3 | 6,78 ms (5,79 bis 11,35) | 16,83 ms (16,33 bis 151,06) | 254,6 (34,0 bis 394,0) | 0,0 | 262,6 (36,0 bis 390,0) | 1,5 % (1,5 bis 1,7) | 98,5 % (98,3 bis 98,5) | 12 Prozesse |
| 1080p60-h264 | MpvBackend, kopflos (Vorlauf 8,33 ms, Schleife mit Echtzeitpriorität) | 3 | 1,19 ms (0,58 bis 1,95) | 1,83 ms (1,02 bis 2,44) | 291,2 (229,5 bis 336,0) | 0,0 | 0,0 | 2,5 % (1,7 bis 3,9) | 97,5 % (96,1 bis 98,3) | 12 Prozesse |
| 2160p60-hevc10 | eigene Pipeline, kopflos (Uhr simuliert, Schleife mit Echtzeitpriorität, Pumpe normal) | 3 | 744,38 ms (275,24 bis 1019,05) | 2625,29 ms (1155,58 bis 3311,25) | 1808,0 (1760,0 bis 2068,0) | 0,0 | 1584,0 (1430,0 bis 1650,0) | 13,6 % (13,1 bis 13,9) | 86,4 % (86,1 bis 87,0) | 12 Prozesse |
| 2160p60-hevc10 | eigene Pipeline, kopflos (Uhr simuliert, Schleife mit Echtzeitpriorität, Pumpe Echtzeit) | 3 | 4109,13 ms (2864,32 bis 5756,18) | 8094,27 ms (6914,96 bis 11436,79) | 2464,0 (2348,0 bis 2662,0) | 0,0 | 1420,0 (1162,0 bis 1428,0) | 11,1 % (9,0 bis 11,5) | 88,9 % (88,5 bis 91,0) | 12 Prozesse |
| 2160p60-hevc10 | MpvBackend, kopflos (Vorlauf 8,33 ms, Schleife mit Echtzeitpriorität) | 3 | 848,05 ms (294,58 bis 1250,26) | 3173,72 ms (1605,56 bis 4994,92) | 3288,0 (2752,0 bis 3290,0) | 0,0 | 2084,0 (1844,0 bis 2960,0) | 11,1 % (8,9 bis 12,7) | 88,9 % (87,3 bis 91,1) | 12 Prozesse |
| 2160p60-av1 | eigene Pipeline, kopflos (Uhr simuliert, Schleife mit Echtzeitpriorität, Pumpe normal) | 3 | 11,59 ms (6,62 bis 13,81) | 243,92 ms (56,94 bis 337,35) | 462,0 (386,0 bis 504,0) | 0,0 | 458,0 (378,0 bis 490,0) | 6,4 % (6,3 bis 6,7) | 93,6 % (93,3 bis 93,7) | 12 Prozesse |
| 2160p60-av1 | eigene Pipeline, kopflos (Uhr simuliert, Schleife mit Echtzeitpriorität, Pumpe Echtzeit) | 3 | 6,78 ms (4,57 bis 9,92) | 16,23 ms (13,17 bis 67,17) | 244,0 (118,0 bis 290,0) | 0,0 | 236,0 (112,0 bis 282,0) | 6,9 % (6,7 bis 6,9) | 93,1 % (93,1 bis 93,3) | 12 Prozesse |
| 2160p60-av1 | MpvBackend, kopflos (Vorlauf 8,33 ms, Schleife mit Echtzeitpriorität) | 3 | 7,71 ms (6,78 bis 8,18) | 119,27 ms (86,43 bis 120,46) | 1526,0 (1402,0 bis 1564,0) | 0,0 | 0,0 | 13,0 % (13,0 bis 14,6) | 87,0 % (85,4 bis 87,0) | 12 Prozesse |

Wie die Spalten zu lesen sind:

- **Fehler** ist die Uhr des Pfads minus der Zeitstempel des Frames, das ein Durchgang bekommt, ohne die erste
  Sekunde. Beim `MpvBackend` gibt mpv das Frame 8,33 ms vor seiner Zeit heraus (halbe Bildperiode), bei der eigenen
  Pipeline, sobald es fällig ist: die Mittel sind darum nur innerhalb eines Pfads vergleichbar, bis die eigene
  Pipeline denselben Vorlauf hat.
- **Verworfen und wiederholt zählen je Pfad anders.** Die eigene Pipeline verwirft ein Bild, das zu spät fertig wurde,
  und der Durchgang dafür zählt als wiederholt; was am Ende des Laufs noch zurückliegt,
  zählt nicht als verworfen. mpv meldet als verworfen nur, was seine Ausgabe oder sein Decoder fallen ließ; ein
  Durchgang ohne neues Bild zählt als wiederholt. Vergleichbar ist die Zahl der Durchgänge ohne neues Bild
  (wiederholt/min).
- **CPU Prozessbaum** ist die Prozessorzeit des Players und seiner Hilfsprozesse (viermal je Sekunde abgetastet, nur
  unter Windows) als Anteil aller zwölf logischen Prozessoren. Beim `MpvBackend` steckt darin das Rendern jedes Bildes
  in den Speicher als RGB (Software-Renderer von mpv), bei der eigenen Pipeline kein Rendern: der kopflose Lauf holt
  das Frame nur ab. Die Spalte ist darum kein Vergleich für die Zeile „CPU-Last“ des Gates; der braucht das Fenster
  (`takt-player` gegen `mpv --hwdec=auto` auf demselben Bildschirm) und steht in der Abnahme-Runde.

Was die Läufe zeigen, alles unter Last:

- **Die Uhr lief vor dem ersten Bild los; das ist behoben.** Der Ton startete, sobald 50 ms davon dekodiert waren,
  das erste Bild von 4K braucht aber rund ein Drittel einer Sekunde: jeder Start und jeder Sprung verlor die Bilder
  dazwischen. Jetzt wartet der Ton auf das erste Bild (höchstens 1 s, `sound::PICTURE_WAIT`), und ohne Tonspur
  startet das Bild die Uhr. Verworfen in der ersten Sekunde, je drei Läufe vorher und nachher: 1080p H.264 1 bis 10,
  jetzt 0; 4K HEVC 14 bis 21, jetzt 0 bis 5; 4K AV1 19 bis 22, jetzt 2 bis 4. Die Tabellen oben sind danach gemessen.
- **Die Schleife der Anzeige braucht die Echtzeitpriorität, die der Render-Thread des Fensters hat.** Der allererste
  Durchgang der Messung lief ohne sie: die Schleife bekam dann 930 bis 1450 von 1800 Durchgängen, in beiden Pfaden,
  und jeder verpasste war bei der eigenen Pipeline ein verworfenes Bild (900 bis 1750 je Minute). Beide Messschleifen
  fragen jetzt wie das Fenster danach (nur unter Windows, `ui::raise_priority`).
- **Unter derselben Fremdlast hatte die eigene Pipeline weniger Durchgänge ohne neues Bild als das `MpvBackend`**
  (Median 18 gegen 122, 410 gegen 1184 und 40 gegen 1004 je Minute), aber bei 4K HEVC den größeren Verzug (p99 348
  gegen 46 ms). Das `MpvBackend` rendert dabei jedes Bild in Software; ein Urteil über das Gate ist das nicht.
- **4K HEVC 10 bit hält unter zwölf Lastprozessen kein Pfad**: beide fallen um Zehntelsekunden bis Sekunden zurück.
- **Der Pumpen-Thread fragt jetzt nach Echtzeitpriorität** (`BackendOptions::pump_around`, der Player setzt es;
  `TAKT_PUMP_PRIORITY=normal` schaltet es für eine Messung ab). Belegt ist der Gewinn bei 4K AV1: Durchgänge ohne
  neues Bild unter Nebenlast im Median 244 statt 462 je Minute (118 bis 290 gegen 386 bis 504), eine Reihe vor dem
  Fix der Uhr zeigte dieselbe Richtung. Für die zwei anderen Clips liefen beide Einstellungen abwechselnd, je fünf
  Paare: 1080p H.264 164 statt 230, besser nur in drei von fünf Paaren; 4K HEVC 2546 statt 2382, also kein Gewinn,
  und in der Reihe oben war sie dort schlechter (vermutlich fehlt dem Decoder-Hilfsprozess die Prozessorzeit, er
  läuft mit normaler Priorität). Entschieden für die
  Echtzeitpriorität, weil sie einem Pfad hilft, der den Film schafft, und die Vorgabe aus Phase 0 ist (der
  Decoder-Thread übernimmt die Priorität des Füll-Threads); auf einer ruhigen Maschine mit `--load 12` zu bestätigen
  (`--seconds 30 --paths own`: die Nebenlast ist auf fünf Minuten begrenzt, `--load-limit`).

Nicht gemessen: eine ruhige Maschine, fünf Minuten je Lauf, das Fenster (Rendern, GPU, echter Bildschirm), `mpv` selbst
(`--mpv` öffnet ein Fenster), ein Ausgabegerät, das alte Testgerät, Linux und macOS (dort misst das Skript keine
Prozessorzeit und die Schleife bleibt bei normaler Priorität).

---

## Sicherheit und Angriffsflaeche

Neu in dieser Phase, absehbar aus der Planung:

* **Demuxer im eigenen Prozess** und **das IPC-Protokoll selbst**: gebaut, siehe
  [Stand Hilfsprozesse und Demuxer](#stand-hilfsprozesse-und-demuxer).
* **Decoder** (dav1d, FFmpeg-Decoder, Hardware-Decoder über den Treiber). Ein Hardware-Decoder parst Bitströme im
  Treiber, außerhalb jeder Sandbox von Takt.
* **Untertitel** (libass): gehört nach Phase 0 in dieselbe Sandbox wie der Demuxer.
* **Fuzzing**: die Leseseite des IPC-Protokolls hat ein `cargo-fuzz`-Ziel, siehe
  [Fuzzing der Leseseite](#fuzzing-der-leseseite). Die Parser-Schicht darunter ist libavformat selbst und
  liegt hinter der Prozessgrenze; eigene Bitstream-Parser (`takt-fmt`) bekommen ihr Ziel, wenn sie entstehen.

### Stand Hilfsprozesse und Demuxer

*Stand 2026-11-17, `takt-ipc` und `takt-demux` (`takt/takt-demux-libavformat-wrapper`).*

Container werden nie im Hauptprozess geparst. `takt_demux::Demuxer` startet je Datei `takt-demux-helper`; nur
dieses Programm linkt libavformat (die Bibliothek `takt-demux` enthält kein FFmpeg und kein `unsafe`, der Test
`the_client_links_no_ffmpeg` hält das fest). Der Prozessschnitt ist zugleich der Lizenzschnitt: `takt-ipc` ist
Zone 1 und hängt von keinem anderen Crate ab, damit ein Zone-3-Prozess das Protokoll unter jeder Lizenz
sprechen kann.

**Rechte des Hilfsprozesses** (die Frage von oben, geprüft):

| Was | Stand | Beleg |
|---|---|---|
| Welche Datei er liest | nur die geöffnete: er erbt ein Handle und bekommt keinen Pfad; gelesen wird über Callbacks, nicht über ein Protokoll von libavformat | `a_file_reaches_the_helper_as_a_handle`, `ffi.rs` (`read_cb`) |
| Was libavformat von sich aus öffnen darf | nichts: die Protokoll-Whitelist nennt kein Protokoll, und nimmt die Bibliothek eine der beiden Whitelists nicht an, wird die Datei nicht gelesen | `ffi.rs` (`NO_PROTOCOL`, Prüfung nach `avformat_open_input`) |
| Welche Parser laufen | eine feste Liste: Matroska, WebM, die MP4-Familie; jeder weitere Container ist eine Entscheidung | `a_container_that_is_not_on_the_list_is_refused` (eine korrekte WAVE-Datei) |
| Eigene Prozesse starten | unter Windows nicht (Job-Objekt, höchstens ein Prozess); unter Linux und macOS seit 2026-12-25 durch die Sandbox gesperrt | `a_helper_cannot_start_a_process_of_its_own`, `a_confined_helper_reaches_no_file_no_socket_and_no_program` |
| Speicher | 2 GiB: zugesicherter Speicher unter Windows (Job-Objekt), Adressraum unter Linux (`RLIMIT_AS`); macOS setzt beides nicht durch | `the_memory_limit_refuses_a_large_allocation` |
| Netz, übrige Dateien des Benutzers, Registry | seit 2026-12-25 gesperrt: unter Linux mit `no_new_privs`, Landlock und seccomp, unter Windows mit einem eingeschränkten Token, niedriger Integrität und einem Job, unter macOS mit dem Sandbox-Profil für reines Rechnen. Der Hilfsprozess meldet, was gilt | `a_confined_helper_reaches_no_file_no_socket_and_no_program`; Grenzen siehe unten |

**Was ein Absturz oder ein Hänger dort im Hauptprozess auslöst:** einen Fehlerwert, keinen Absturz.
`DemuxError::Helper` nennt den Grund (beendet mit Code, Frist verpasst, Herzschlag steht, Limit überschritten,
Protokoll gebrochen); die Datei wird mit einem neuen Hilfsprozess neu geöffnet. Jeder Lesevorgang und jedes
Paket ist ein Herzschlag: ein Parser in einer Endlosschleife ohne Lesen ist nach 5 s beendet, einer, der ohne
Ende liest, nach 512 MiB ohne Paket. Stirbt der Hauptprozess, endet der Hilfsprozess mit ihm (sein stdin
schließt, ein eigener Thread wartet nur darauf; unter Windows zusätzlich das Job-Objekt). Belege:
`a_helper_that_hangs_is_ended_by_the_watchdog`, `a_helper_that_never_answers_is_ended_at_the_deadline_of_the_call`,
`a_helper_does_not_outlive_its_parent`, `too_much_on_stderr_ends_the_helper`, `a_helper_that_floods_the_pipe_is_ended`,
`cut_off_files_end_in_an_answer`, `damaged_files_end_in_an_answer` (36 beschädigte Dateien, der Hilfsprozess
ging dabei kein Mal verloren: libavformat 9.0 kommt mit ihnen zurecht).

**Die Leseseite** behandelt Pipe und Ring wie eine fremde Datei:

* Pipe: die Länge eines Frames wird gegen das Limit geprüft, bevor ein Byte der Nutzlast gepuffert ist;
  reservierte Bits müssen null sein; ein Strom, der einmal gelogen hat, hat keine Frame-Grenze mehr.
* Ring: jede Seite führt ihren Zähler für sich und liest den der anderen als Behauptung (höchstens die
  Kapazität voraus, Vielfaches von 8); der Kopf eines Records trägt ein Prüfwort, passt in das Limit und in
  das, was der Schreiber geschrieben haben will. Die Nutzlast wird herauskopiert, bevor sie angesehen wird;
  auf den geteilten Speicher gibt es nie eine Referenz. Ein Record lässt sich auch in Teilen lesen
  (`RingReader::peek`): seine Länge ist dann die einmal kopierte und geprüfte, und jeder Teil wird gegen sie geprüft,
  auch wenn der Schreiber Kopf und Zähler inzwischen ändert
  (`a_writer_that_changes_a_record_under_the_reader_changes_no_boundary`).
* Demux-Nachrichten: ein Stream-Index muss existieren, eine Zeitbasis ein positiver Bruch aus zwei Zahlen
  unter 2^31 sein, ein Zeitstempel nie die „kein Wert“-Zahl, Dauern und Positionen nie negativ, reservierte
  Bytes null; Namen sind druckbares ASCII, Titel und Fehlertexte werden gekürzt und von Steuerzeichen befreit.
* Seitendaten eines Pakets: höchstens zwei Einträge (jede Art einmal) und 1 MiB + 24 Bytes, gelesen aus der einen
  geprüften Kopie des Records; eine unbekannte Art, eine doppelte oder eine falsche Länge beendet den Hilfsprozess
  (`side_data_that_is_none_ends_the_helper`). Liste und Gründe: [PROCESSES.md](../PROCESSES.md).
* Wer lügt, wird beendet, und der Demuxer bleibt beim Fehler: was derselbe Prozess sonst noch in den Ring
  geschrieben hat, wird nicht mehr ausgeliefert (`tests/liar.rs`, ein Hilfsprozess, der mit Absicht lügt).

Im Review der eigenen Commits gefunden und behoben (2026-11-17): die Bindings lagen zuerst in der Bibliothek,
womit jedes Programm, das den Demuxer benutzt, FFmpeg mitgeladen hätte (`ae5bafc`); der Watchdog zählte ab
Prozessstart statt ab dem Handshake; unter Windows konnte ein zweiter, gleichzeitig gestarteter Hilfsprozess
die Handles des ersten erben (`4ce8e9f`).

### Stand Software-Decoder

*Stand 2026-11-17, `takt-decode` (`takt/takt-decode-software-pfad`).*

Bitströme werden nie im Hauptprozess dekodiert. `takt_decode::Decoder` startet je Videostream
`takt-decode-helper`; nur dieses Programm linkt libavcodec (die Bibliothek `takt-decode` enthält kein FFmpeg und
kein `unsafe`, `#![forbid(unsafe_code)]`, der Test `the_client_links_no_ffmpeg` hält das für libavcodec fest). Der
Player linkt und lädt weder FFmpeg noch dav1d.

| Was | Stand | Beleg |
|---|---|---|
| Was der Hilfsprozess bekommt | nichts außer seinen Pipes und dem Ring: keine Datei, keinen Pfad, kein Handle. Die Pakete kommen vom Hauptprozess über die Steuer-Pipe | `takt-decode-helper/main.rs` (kein `take_file`), `client.rs` (kein `HelperCommand::file`) |
| Welche Decoder laufen | eine feste Liste: `h264`, `hevc`, `vp9`, und für AV1 `libdav1d`; ein anderer Codec startet gar keinen Hilfsprozess, und der Hilfsprozess prüft die Liste selbst noch einmal | `a_stream_the_software_path_does_not_decode_starts_no_helper`, `proto::CODECS`, `av1_goes_to_dav1d_and_other_codecs_nowhere` |
| Wie viel auf dem Weg zum Decoder liegen kann | höchstens 8 Pakete (Fenster), jedes höchstens 8 MiB: der Hilfsprozess meldet in jedem Record, wie viele Pakete er genommen hat; eine Zahl, die zurückläuft oder über das Gesendete hinausgeht, ist eine Lüge und beendet ihn | `a_helper_that_counts_packets_nobody_sent_has_lied` |
| Speicher, eigene Prozesse, Watchdog, Ende mit dem Elternprozess | wie beim Demuxer (`takt-ipc`), Speicher 3 GiB | Tests von `takt-ipc` |
| Netz, Dateien des Benutzers, Registry | wie beim Demuxer: seit 2026-12-25 unter Linux, Windows und macOS gesperrt | Tests von `takt-ipc`; Grenzen siehe unten |

**Die Leseseite** (`takt_decode::intake`, dieselbe Regel wie beim Demuxer: Bytes aus einem Hilfsprozess sind fremde
Daten):

* Ein Frame-Record wird nur angenommen, wenn sein Format bekannt ist, Breite und Höhe in 1 bis 16384 liegen, jede
  Zeilenlänge mindestens eine Zeile und höchstens 4096 Bytes mehr ist und die Ebenen **genau** so lang sind, wie
  diese Geometrie es verlangt; reservierte Bytes sind null, ein Zeitstempel ist nie die „kein Wert“-Zahl. Erst dann
  wird kopiert, und kopiert wird in ein Frame, dessen Geometrie mit dem Record verglichen ist
  (`a_frame_whose_numbers_do_not_fit_its_bytes_is_refused`, `a_frame_of_another_geometry_is_not_written_to`).
* Der Hilfsprozess kann einen Record ändern, während er gelesen wird. Darum wird sein Ende einmal herauskopiert und
  nur diese Kopie geprüft und benutzt, und kein Byte wird zweimal gelesen (`no_byte_of_a_record_is_read_twice`, mit
  einer Quelle, die jedes gelesene Byte danach ändert). Ändert er die Ebenen, ist das Bild falsch, sonst nichts.
* Samples sind Daten, keine Indizes: 10-bit-Werte gehen für P010 durch eine Maske, planar bleiben sie, wie sie
  kamen. Wer sie später als Index benutzt, muss sie begrenzen.
* Die Farbe eines Bildes sagt der Bitstrom; wo er nichts sagt, die Stream-Tabelle des Containers.
* Fehlertexte von libavcodec werden gekürzt und von Steuerzeichen befreit.
* Ein Bild, das nicht in den Ring passt, und ein Paket, das der Decoder ablehnt, sind Fehler-Records: gezählt, der
  Strom läuft weiter. Ein Pixelformat, das das Protokoll nicht trägt, hat eine eigene Nummer und zählt nicht als
  Fehler; sein Name ist fremder Text und wird auf Kleinbuchstaben, Ziffern und `_` gekürzt, bevor ihn die Leiste zeigt
  (`a_picture_that_does_not_fit_the_ring_is_an_error_not_a_hang`, `damaged_packets_are_counted_and_the_decoder_goes_on`:
  jedes dritte Paket Rauschen, eines leer, eines halbiert; der Hilfsprozess überlebt alle drei Codecs und geht
  ordentlich).

**Was ein Absturz oder ein Hänger dort im Hauptprozess auslöst:** `DecodeError::Helper` mit dem Grund, wie beim
Demuxer; das `SoftwareBackend` meldet ihn einmal aus `next_frame` und ist danach am Ende. Die Datei wird mit zwei
neuen Hilfsprozessen neu geöffnet.

Nicht gebaut: ein Hilfsprozess, der mit Absicht lügt (wie `tests/liar.rs` beim Demuxer); die Regeln der Leseseite
sind über `Intake` ohne Prozess getestet und im Fuzz-Ziel.

### Fuzzing der Leseseite

Ziel `protocol_reader` (`fuzz/`, cargo-fuzz mit libFuzzer; der Harness ist `takt_demux::fuzzing::read_untrusted`
und läuft mit festen Eingaben, allen Schnitten und Bitkippern davon auch in `cargo test`). Es füttert alles, was
der Hauptprozess von einem Hilfsprozess liest: Frames der Pipe und ihre Nachrichten, Zähler und Records des
Rings (auch mit einem lügenden Leser gegen den Schreiber), Stream-Tabelle und Pakete. Geprüft wird nicht nur
„kein Absturz“, sondern auch, was die Parser zusagen: nichts über den Limits, und was angenommen wurde, übersteht
erneutes Senden.

| Datum | Stand | Lauf | Ergebnis |
|---|---|---|---|
| 2026-11-17 | Arbeitsstand vor `989efe6` | 1 min, WSL2 (Arch), Startkorpus aus den echten Encodern | **ein Fund**: eine Stream-Tabelle mit einer Zeitbasis nahe 2^63 wurde angenommen; der Vergleich zweier solcher Zeitstempel lief in `Timestamp::cmp` über 128 Bit hinaus (Panik im Debug-Build, falsche Ordnung im Release-Build). Behoben in `989efe6`: die Leseseite begrenzt beide Teile jedes Bruchs auf das, was FFmpegs `AVRational` halten kann; damit rechnet `Timestamp` exakt. Regressionstest `a_time_base_too_large_for_exact_arithmetic_is_refused` |
| 2026-11-17 | `989efe6` | 1 h (3601 s), WSL2 (Arch) auf STEVESPC, libFuzzer über cargo-fuzz mit Nightly, Eingaben bis 4096 Bytes, Startkorpus aus den echten Encodern (2026-11-17, 11:18:38 bis 12:18:44 UTC) | **kein Fund**: 67 318 990 Läufe, im Mittel 18 694 je Sekunde, 5987 neue Eingaben im Korpus, kein Absturz, kein Artefakt, Spitze 587 MiB Speicher |
| 2026-12-22 | `22fcb30` (Records in Teilen lesen, `RingReader::peek`) | 10 min (601 s), WSL2 (Arch) auf STEVESPC unter fremder Last, Startkorpus aus den echten Encodern (9 Eingaben, neu: `ring-parts`) | **kein Fund**: 4 208 240 Läufe, im Mittel 7002 je Sekunde, 2748 neue Eingaben, Spitze 511 MiB Speicher |
| 2026-12-22 | `15b407e` (Seitendaten der Pakete) | 1 h (3601 s), WSL2 (Arch) auf STEVESPC, beide Ziele zugleich mit niedriger Priorität, Eingaben bis 4096 Bytes, Startkorpus aus den echten Encodern (11 Eingaben, neu: `record-skip-samples`, `record-new-extradata`; 04:20:13 bis 05:20:15 UTC) | **kein Fund**: 35 952 605 Läufe, im Mittel 9984 je Sekunde, 4504 neue Eingaben, kein Artefakt, Spitze 536 MiB Speicher |

Ziel `decode_reader` (seit 2026-11-17; der Harness ist `takt_decode::fuzzing::read_untrusted` und läuft mit festen
Eingaben, allen Schnitten und Bitkippern davon auch in `cargo test`). Es füttert, was der Hauptprozess vom
Decoder-Hilfsprozess liest, durch genau den Code, den der echte Decoder benutzt (`Intake`): den Kopf eines
Frame-Records, die Kopie der Ebenen in ein Frame des Pools (planar, NV12, P010), die Zähler des Paket-Fensters,
Folgen von Records mit vollem und leerem Pool und mit Formatwechsel, dazu was der Hilfsprozess von seinem
Elternprozess liest. Geprüft wird auch, was zugesagt ist: der Pool hält nie mehr Frames als seine Größe, ein Stau
wird einmal gezählt, ein Bild landet in einem Frame seiner Größe.

| Datum | Stand | Lauf | Ergebnis |
|---|---|---|---|
| 2026-11-17 | `3cd6845` | 1 h (3601 s), WSL2 (Arch) auf STEVESPC, libFuzzer über cargo-fuzz mit Nightly, Eingaben bis 4096 Bytes, Startkorpus aus den echten Encodern (13 Eingaben; 2026-11-17, 18:52:31 bis 19:52:54 UTC) | **kein Fund**: 70 009 518 Läufe, im Mittel 19 441 je Sekunde, 4329 neue Eingaben (Korpus am Ende 563), kein Absturz, kein Artefakt, Spitze 514 MiB Speicher |
| 2026-12-22 | `22fcb30` (Ebenen direkt aus dem Ring in das Frame) | 10 min (601 s), WSL2 (Arch) auf STEVESPC unter fremder Last, Startkorpus aus den echten Encodern (15 Eingaben, neu: `ring-planar`, `ring-p010`) | **kein Fund**: 5 730 003 Läufe, im Mittel 9534 je Sekunde, 3166 neue Eingaben, Spitze 464 MiB Speicher |
| 2026-12-22 | `15b407e` (neue Extradata im Paket an den Decoder) | 1 h (3601 s), WSL2 (Arch) auf STEVESPC, beide Ziele zugleich mit niedriger Priorität, Eingaben bis 4096 Bytes, Startkorpus aus den echten Encodern (16 Eingaben, neu: `packet-new-extradata`; 04:20:13 bis 05:20:15 UTC) | **kein Fund**: 32 991 697 Läufe, im Mittel 9161 je Sekunde, 4257 neue Eingaben, kein Artefakt, Spitze 561 MiB Speicher |

Der Fund zeigt auf `takt-core`: `Timestamp::cmp` und `Timestamp::rescale` multiplizieren ungeprüft in `i128`
und halten nur für Zeitbasen, deren Teile klein sind. Für alles, was aus dem Demuxer kommt, stellt die
Protokollgrenze das jetzt sicher; die Funktionen selbst sind unverändert (`takt/takt-core-timestamp-ueberlauf`).
Zwischen `989efe6` und `22fcb30` haben sich Parser nicht geändert, nur der Umgang des Demuxers mit einem Fehler.

### Stand takt-gpu

Die Naht zwischen Decoder und GPU ([GPU.md](../GPU.md)) nimmt Daten an, die aus einem Hilfsprozess stammen können:

- **Ebenen im Systemspeicher**: jede Ebene wird gegen Format, Breite, Höhe und Stride geprüft, bevor ein Byte an
  `write_texture` geht (`PlanesView`); ein Format ohne Texturpfad wird abgelehnt.
- **Texturen**: `TextureFrame::new` prüft Format, Dimension, sichtbare Größe und Scheibe gegen die Textur selbst.
  Beim Import nennt der Aufrufer nur das erwartete Format; Größe und Scheiben liest `open_shared_texture` aus
  der Ressource (die Antwort des Treibers, nicht des Absenders) und prüft sie gegen die Limits des Geräts.
- **Handles**: ein Handle, das keine Textur bzw. kein Zaun dieses Adapters ist, lehnt Direct3D ab; der Test
  `gpu_a_handle_that_is_not_the_texture_it_is_said_to_be_is_refused` hält das fest.
- **Zaunwerte**: die Queue wartet nie auf einen fremden Zaun. `Fence::wait` wartet auf der CPU mit Frist, und ein
  Wert, der nicht kommt, ist ein Fehler des Frames; der Test
  `gpu_a_fence_that_is_never_signalled_is_an_error_of_its_frame_and_stops_nothing` hält das fest.
- **`unsafe`** steht nur in `src/interop/dx12.rs` und `src/interop/d3d11.rs` (benannte FFI-Module, jeder Block
  mit `// SAFETY:`).

### Offen

1. **Sandbox des Betriebssystems: unter Linux, Windows und macOS da.** Seit 2026-12-25 sperrt sich
   ein Hilfsprozess unter Linux selbst ein, bevor er ein fremdes Byte liest (`no_new_privs`, Landlock ohne Regel,
   seccomp-Filter als Verbotsliste; `docs/PROCESSES.md`), und meldet im Handshake, welche Schicht gilt. Fehlt
   eine (älterer Kernel, Container), läuft er weiter und sagt es. Unter Windows läuft er seit 2026-12-25 mit
   einem eingeschränkten Token, das nichts öffnet, was einen Namen hat, mit niedriger Integrität und unter einem
   Job, der ihn von Zwischenablage und Desktop fernhält; für den Start leiht sich sein erster Faden ein zweites
   Token und gibt es ab, bevor er ein fremdes Byte liest. Das Netz sperrt dort keine eigene Schicht: ein Socket
   scheitert, weil die Socket-Bibliothek unter dem Token nicht startet (gemessen, keine Zusage des Systems).
   Unter macOS gibt er sich mit `sandbox_init` das Profil für reines Rechnen: kein Pfad, kein Socket, kein
   Programm; ob er dort noch einen Dienst des Systems nachschlagen kann, prüft kein Test.
2. **macOS**: kein Speicherlimit, denn das System nimmt `RLIMIT_AS` nicht an (`docs/PROCESSES.md`). `takt-ipc` und der
   Demuxer ohne FFmpeg sind dort getestet. Der Lauf mit FFmpeg ist seit 2026-12-09 in der CI (Job `ffmpeg`, Teil 3,
   arm64): FFmpeg n9.0.2 und dav1d 1.5.5 aus dem Quelltext an gepinnten Commits (`scripts/build-ffmpeg-macos.sh`),
   `cargo test -p takt-demux -p takt-decode` mit den Bindings gegen die echte Bibliothek, und die Offsets beider
   Hilfsprozesse gegen die Header (`scripts/check-layout-offsets.py`). Ein Zielgerät gibt es weiterhin nicht
   (kein Handlauf, nur CI).
3. **Unter Unix erbte ein Hilfsprozess**, was im Hauptprozess ohne close-on-exec offen ist (erledigt am
   2026-12-25, `takt/takt-ipc-os-sandbox`): std öffnet alles mit dem Flag, eine C-Bibliothek im Hauptprozess
   (libmpv) muss das nicht tun. Jetzt setzt das Kind vor `exec` das Flag auf alles ab Deskriptor 3
   (`close_range` unter Linux ab 5.11, sonst einzeln bis zum Limit offener Dateien, höchstens bis 65 536) und
   nimmt es nur von den genannten wieder weg: Ring und übergebene Dateien.
4. **Zwischen Start und Job-Zuweisung** lief ein Hilfsprozess unter Windows einen Augenblick ohne Job (erledigt am
   2026-12-25, `takt/takt-ipc-os-sandbox`). Jetzt entsteht er angehalten, kommt unter den Job und läuft erst
   dann los; `takt-ipc` startet ihn dafür selbst (`CreateProcessW`), weil std das auf stabilem Rust nicht kann.
   Derselbe Start nennt die Handles, die der Hilfsprozess erbt (Pipes, Ring, übergebene Dateien): ein Handle, das
   anderer Code im Hauptprozess vererbbar gelassen hat, erreicht ihn nicht mehr
   (`a_helper_does_not_see_a_handle_the_parent_left_inheritable`).
5. **Polling statt Ereignis**: ein leerer oder voller Ring wird mit Pausen bis 1 ms abgefragt. Für einen
   Demuxer, der dem Decoder vorausliest, genügt das (Durchsatz siehe Performance); die Latenz eines Pakets
   bei leerem Ring ist nicht gemessen (`takt/ruhige-messlaeufe-und-luecke-im-fenster`; mit dem Decoder im
   Hilfsprozess wird die Zahl gebraucht).
6. **Seitendaten der Pakete** (erledigt am 2026-12-22, `takt/takt-demux-seitendaten-der-pakete`): das Protokoll
   überträgt eine neue Codec-Konfiguration und die zu verwerfenden Samples, der Decoder nimmt die Konfiguration an; eine
   Datei, die sie nur über Seitendaten wechselt, dekodiert in beiden Teilen bitgleich zu `ffmpeg`, auch nach einem
   Sprung. Die zu verwerfenden Samples kommen an, benutzt werden sie erst mit dem Ton
   (`takt/eigene-pipeline-ton`). HDR10+ und Dolby-Vision-Metadaten verwirft der Hilfsprozess, solange sie niemand
   liest ([PROCESSES.md](../PROCESSES.md)).
7. **Die Bindings sind an eine FFmpeg-Hauptversion gebunden** (9.0); Build und Hilfsprozess verweigern eine
   andere. Ein Versionssprung ist Handarbeit nach `crates/takt-demux/layout/README.md`.
8. **Nur eigene Testclips**: der Vergleich mit `ffprobe` läuft über Clips aus `scripts/`, nicht über echte
   Dateien mit vielen Spuren, Anhängen und alten Muxern (`takt/takt-demux-echte-dateien-gegen-ffprobe`). Dasselbe
   gilt für den Decoder: bitgleich zu `ffmpeg` und PSNR gegen libmpv sind an fünf erzeugten Clips belegt, nicht an
   Filmen (Interlacing, wechselnde Auflösung, kaputte Streams aus der Praxis).
9. **Die eigene Pipeline spielt nur das Bild.** Kein Ton (die Uhr läuft auf der stummen Tonausgabe des Players),
   keine Untertitel, keine Spurwahl; das Fenster sagt es. Ton ist `takt-audio` plus ein Audio-Decoder im
   Hilfsprozess, nicht Teil des Software-Pfads für Bilder (`takt/eigene-pipeline-ton`).
10. **Zwei Kopien je Bild** (eine im Hilfsprozess, eine im Hauptprozess; bis 2026-12-22 waren es drei, siehe
    Performance).
11. **Der Pumpen-Thread läuft mit normaler Priorität** (erledigt am 2026-12-25 für Windows, siehe
    [Timing und CPU-Last](#timing-und-cpu-last-der-eigenen-pipeline-2026-12-25)): der Player fordert für ihn
    Echtzeitpriorität an. Linux und macOS bleiben bei normaler Priorität.
12. **Formate** (erledigt am 2026-12-25, `takt/takt-decode-weitere-pixelformate`): 4:2:0, 4:2:2 und 4:4:4, je in 8, 10
    und 12 bit. Der Hilfsprozess reicht durch, was der Decoder liefert, und wandelt nicht: das Bild bleibt bitgleich,
    `libswscale` kommt nicht in den Hilfsprozess, und Tiefe und Chroma-Raster rechnet der Shader aus derselben Matrix
    wie bisher. Belegt mit je einem Clip für jedes der sechs neuen Formate, Byte für Byte gegen `ffmpeg`, und mit
    allen neun auf der GPU (WARP) gegen die CPU-Referenz; 4:4:4 in 8 bit hat wie bisher keinen Clip. Weiter ohne
    Bild: nur Luma, RGB (`gbrp`), Alpha, 4:4:0 und mehr als 12 bit; die Leiste sagt das einmal je Datei, der Ton
    spielt.
13. **Eine Installation bringt die Hilfsprogramme nicht mit** (`scripts/build-install.ps1`, das Rolling-Zip): die
    eigene Pipeline spielt aus dem Checkout. Das Zip ist ohnehin ohne FFmpeg gebaut
    (`takt/installation-bringt-hilfsprogramme-mit`).
14. **Der Vergleich mit libmpv** (erledigt am 2026-12-23, `takt/eigene-pipeline-gegen-libmpv-unter-linux`) lief nur unter
    Windows. Jetzt läuft er auch im Job `libmpv-linux`: das Linux-Archiv der LGPL-FFmpeg (dieselbe Fassung, derselbe
    SHA-256 wie im Job `ffmpeg`) baut die Hilfsprozesse, libmpv 0.41.0 aus Ubuntu lädt die FFmpeg von Ubuntu
    (`libavcodec.so.62`), das Archiv hat `.so.63`: die beiden begegnen sich nicht, auch mit `LD_LIBRARY_PATH` auf das
    Archiv. Gemessen auf dem Runner: niedrigstes PSNR 55,98 dB (H.264), 55,94 (HEVC), 56,01 (AV1), 56,13 (VP9),
    51,79 dB und 51,94 dB für 10 Bit, also dieselben Schwellen wie unter Windows (45 und 42 dB). Siehe
    Bildgleichheit.
15. **Ein Zaun, der nie signalisiert wird, hielt die Queue an** (erledigt am 2026-12-22,
    `takt/takt-gpu-zaun-eines-hilfsprozesses-begrenzen`). `takt-gpu` ließ die Queue von wgpu auf der GPU auf den Zaun
    eines importierten Bildes warten; starb der Prozess, der ihn signalisieren soll, mitten im Bild, wartete die Queue
    für immer, und mit ihr das Fenster. Jetzt wartet `Fence::wait` auf der CPU, höchstens 250 ms und je totem Zaun nur
    einmal, bevor die Queue etwas von dem Bild sieht; ein ausgebliebener Wert ist ein Fehler des Frames
    ([GPU.md](../GPU.md#ein-zaun-der-nie-kommt)). Offen bleibt der Preis: eine Quelle, die jedes Bild knapp vor der
    Frist signalisiert, bremst das Fenster.
16. **Der Import ist nur unter Windows auf DX12 umgesetzt und nur auf einer Nvidia-Karte und WARP geprüft.**
    Intel und AMD (`takt/takt-gpu-import-texture-array-und-andere-grafikkarten`) und macOS stehen aus. Für Linux gibt es
    einen gemessenen Prototyp ([oben](#zero-copy-unter-linux-2026-12-29)), in `takt-gpu` noch nichts. Der Texture-Array-Modus eines Decoders ist seit dem
    2026-12-22 geprüft: Bilder aus beiden Scheiben eines geteilten Arrays, NV12 und P010
    ([GPU.md](../GPU.md#fremde-texturen-importieren)).
17. **Tonemapping ohne Metadaten** (erledigt am 2026-12-23, `takt/takt-gpu-hdr-metadaten-und-chroma-lage`): `FrameMeta`
    trägt Mastering-Angaben, MaxCLL und MaxFALL, die Matrix und die Lage des Chromas, und `takt-gpu` rechnet damit
    ([HDR10 gegen mpv](#hdr10-gegen-mpv-2026-12-23)). Offen bleiben Metadaten, die mit dem Bild wechseln (HDR10+).

---

## Was in dieser Phase entschieden wurde

| Entscheidung | Grund | Revidierbar? |
|---|---|---|
| 2026-11-17: die Pipeline-Bausteine werden vor Gate 0 begonnen (Autor) | Demuxer und IPC-Muster hängen nicht an der Antwort von Gate 0; fällt sie negativ aus, bleibt das Muster für Encoder, VST3-Bridge und KI-Dienste | ja, die Crates sind noch nicht im Player verdrahtet |
| `takt-ipc` liegt in Zone 1 und hängt von keinem anderen Takt-Crate ab | Zone-3-Prozesse tragen eigene Lizenzen (GPL-Bridge, Modell-Lizenzen) und müssen das Protokoll trotzdem linken können; es ist außerdem Byte für Byte dokumentiert | ja |
| `takt-ipc` ist das eine Zone-1-Crate mit `unsafe`, alles im Modul `ffi` | Geteilter Speicher zwischen Prozessen und die Systemaufrufe dafür gehen nicht ohne | nein, solange das Muster gilt |
| Der Ring aus `takt-audio` wird nicht wiederverwendet, nur sein Muster | Dort teilen zwei Threads, die einander trauen, ein `Arc`; hier schreibt ein Prozess, der fremde Dateien parst. Gleiche Ordnungen, neue Leseregeln, Records variabler Länge | ja |
| Steuerkanal ist stdin/stdout des Hilfsprozesses | Geht mit std auf allen drei Plattformen ohne eigene Systemaufrufe, und das Schließen von stdin ist zugleich das Signal „Elternprozess ist fort“ | ja |
| FFmpeg-Bindings von Hand (rund zwanzig Funktionen, der Anfang von vier Strukturen) statt `ffmpeg-sys-next` oder `rsmpeg` | `ffmpeg-sys-next` steht unter WTFPL (nicht in `deny.toml`); beide Wege erzeugen ihre Bindings mit bindgen (libclang auf jeder Baumaschine, ein Build-Baum größer als das Crate). Preis: Bindung an eine Hauptversion, abgesichert durch Build-Prüfung, Laufzeit-Prüfung, geprüfte Offsets und den Vergleich mit `ffprobe` | ja: wird die Liste der Funktionen lang oder kommt `takt-decode` mit libavcodec dazu, neu abwägen (dann mit Frage zur Lizenz) |
| 2026-11-17: der Software-Decoder (libavcodec, dav1d) wird ebenfalls ein Hilfsprozess (Autor) | Ein Decoder parst fremde Bitströme wie der Demuxer Container; im Hauptprozess wäre die Demux-Grenze nur halber Schutz, und der Player lüde FFmpeg. Preis: eine Kopie je Frame in den `FramePool` | ja, wenn die Messung der Kopie bei 4K60 dagegen spricht |
| 2026-11-17: die Bindings bleiben auch für libavcodec von Hand (Autor) | Keine neue Lizenz (WTFPL), kein libclang auf der Baumaschine | ja |
| Die Bindings gehören zum Hilfsprogramm, nicht zur Bibliothek | Wer den Demuxer benutzt, darf FFmpeg weder linken noch laden; sonst ist die Prozessgrenze nur Dekoration | nein |
| Die Datei kommt als geerbtes Handle, nie als Pfad | Der Hilfsprozess braucht damit kein Recht auf das Dateisystem: Voraussetzung für eine spätere Sandbox, und ein Container kann libavformat nichts anderes öffnen lassen | nein |
| Feste Liste der Demuxer (Matroska, WebM, MP4-Familie) | Jeder Container ist ein Parser mehr über fremde Bytes; was der Player nicht braucht, läuft nicht | ja, je Container eine Zeile |
| Zeitstempel reisen als Ticks, die Zeitbasis einmal je Stream; Brüche sind auf 31 Bit je Teil begrenzt | Exakt wie im Container (nie `f64`), und in diesem Bereich rechnet `Timestamp` ohne Überlauf (Fuzz-Fund) | ja |
| 2026-12-22: von den Seitendaten der Pakete reisen nur zwei Arten (neue Extradata, zu verwerfende Samples) | Jede Art ist ein Parser mehr über fremde Bytes; übertragen wird, was ein Teil von Takt oder eine offene Task liest. Preis: jede weitere Art hebt die Version des Protokolls | ja, je Art ein Eintrag |
| 2026-12-22: der Demux-Hilfsprozess wiederholt eine gewechselte Konfiguration nach jedem Sprung | libavformat meldet sie nur einmal; verwirft der Sprung dieses Paket, dekodiert der Rest des Stroms nicht. Der Hauptprozess müsste sonst wissen, was in den verworfenen Paketen stand | ja |
| Ein Sprung trägt eine Seriennummer; Pakete von davor verwirft die Leseseite | Keine Seite muss die andere anhalten, um den Ring zu leeren | ja |
| Limits des Demuxers: Ring 16 MiB, Paket bis 8 MiB, Speicher 2 GiB, Herzschlag 5 s, Öffnen 30 s | Reicht für 4K-Intra-Frames; ein größeres Paket wird gemeldet und ausgelassen, statt den Strom zu beenden | ja, Felder von `takt_demux::Options` |
| 2026-11-17: Pakete gehen über die Steuer-Pipe zum Decoder, nur die Bilder über den Ring; ein Fenster von 8 Paketen begrenzt, was unterwegs ist | Der Ring von `takt-ipc` hat eine Richtung; Pakete sind klein gegen Bilder (4K60: unter 10 MiB/s gegen 1,4 GiB/s). Der Hilfsprozess meldet in jedem Record, wie viele Pakete er genommen hat; ist sein Ring voll, nimmt er keine, und der Stau reicht ohne eigenes Signal bis zum Demuxer | ja: ein zweiter Ring in `takt-ipc`, wenn die Pipe misst, dass sie stört |
| 2026-11-17: VP9 steht auf der Liste der Decoder (Autor) | WebM steht auf der Liste des Demuxers, und sein üblicher Codec ist VP9; ohne ihn spielte eine WebM-Datei über die eigene Pipeline nicht. Preis: ein Parser mehr für fremde Bitströme, im Hilfsprozess | ja, eine Zeile |
| 2026-11-17: dav1d über den Decoder `libdav1d` von libavcodec, nicht über die API von dav1d | Die LGPL-Builds, gegen die der Hilfsprozess ohnehin linkt, bringen dav1d mit; ein zweites handgeschriebenes Binding und eine zweite Bibliothek zum Laden lieferten dieselben Bilder. libavcodecs eigener AV1-Decoder braucht Hardware und steht nicht auf der Liste | ja |
| 2026-11-17: der Pool hat eine feste Größe je Format; wechselt der Strom Größe, Format oder Farbe, entsteht ein neuer Pool | `FramePool` hat eine Geometrie. „Kein Nachallozieren“ gilt für die Erschöpfung (der Verbraucher kommt nicht nach), nicht für einen Strom, der andere Bilder liefert | ja |
| 2026-11-17: das `SoftwareBackend` positioniert in beiden Modi frame-genau | Die Uhr des Aufrufers steht am Ziel, nicht am Keyframe; Bilder vor dem Ziel werden gezählt und nicht kopiert. Preis: bei langen GOPs dekodiert ein Sprung bis zu einer GOP | ja, wenn ein Modus „zum Keyframe“ mit eigener Uhr gebraucht wird |
| 2026-11-17: nach dem Umschalten der Pipeline geht die Datei frame-genau weiter | Ein Sprung zum Keyframe davor würde eine lange GOP um Sekunden zurückwerfen (gemessen am Testclip mit Keyframes alle 4 s) | ja |
| 2026-11-17: die Bildgleichheit wird an angehaltenem libmpv mit exakten Sprüngen gemessen, nicht im Lauf | Im Lauf stempelt das `MpvBackend` mit der Position beim Rendern; unter Last ist das die Zeit eines Nachbarn, und ein Test, der davon abhängt, ist ein Lasttest | ja |
| `takt-gpu` bleibt auf wgpu; fremde Texturen kommen über wgpu-hal-Interop herein, nicht über `ash` direkt (2026-11-17, Empfehlung des Zero-Copy-Spikes) | Auf Windows gemessen: Import ohne CPU-Kopie gelingt mit dem gelockten wgpu 27.0.1, NV12 und P010, ohne Fork. Unter Linux seit 2026-12-29 mit VA-API auf Intel-Grafik ebenso gemessen (`vulkan::Device::texture_from_raw`), dort mit eigenem `ash`-Code für den DMA-BUF-Import, die Barrieren und das Warten auf dem Gerät von wgpu | Ja: zeigt Vulkan Video (Nvidia, nicht gemessen) eine Sackgasse bei den Queues, gilt „Neu bewerten“ aus der Technologie-Tabelle des KONZEPTs |
| Windows: D3D11VA mit geteilter Textur (`OpenSharedHandle`, eine GPU-Kopie) als erster Hardware-Weg, D3D12VA direkt (keine Kopie) als spätere Optimierung (2026-11-17, Empfehlung des Spikes) | Gleiche CPU-Last wie der direkte Weg, aber Decoder und Renderer teilen keinen Zustand an Referenzbildern, und FFmpegs D3D11VA spielt Material, an dem sein D3D12VA hier scheitert | Ja, hinter der Schnittstelle von `takt-decode` |
| `GpuFrame` trägt eine `wgpu::Texture` (NV12/P010, zwei Ebenen-Views) plus sichtbare Größe, Bereitschaftssignal und Rückgabe-Guard; der CPU-Puffer bleibt die zweite Variante (2026-11-17, Vorschlag des Spikes für `takt-gpu`) | Beide Wege enden im selben Shader und Bind-Group-Layout; das wgpu-Gerät entsteht vor dem Decoder und braucht `TEXTURE_FORMAT_NV12` und `TEXTURE_FORMAT_P010` | Ja, bis `takt-gpu` die Schnittstelle festschreibt |
| 2026-11-17: ein Shader (`layer.wgsl`) für alle Formate statt je einem für NV12 und `rgb0`; die Umrechnung reist als affine Matrix im Uniform | Zwei und drei Ebenen, 8 und 10 bit, limited und full, drei Matrizen und vier Transferpfade wären sonst ein Dutzend Shader; die CPU-Referenz (`colour.rs`) rechnet dieselbe Matrix, also gibt es eine Quelle der Zahlen | ja |
| 2026-11-17: HDR nach SDR mit der EETF aus BT.2390 auf der größten Komponente, Zielweiß 203 nits (BT.2408), Spitze der Quelle 1000 nits ohne Metadaten | Eine genormte Kurve mit nachrechenbaren Punkten statt einer eigenen; die größte Komponente hält den Farbton und lässt nichts über das Zielweiß laufen | ja, `ToneMap` je Lage |
| 2026-12-23: die Spitze eines PQ-Stroms ist die des Mastering-Displays, ohne sie MaxCLL; ohne beides 1000 nits | MaxCLL fehlt oft oder ist falsch, ein zu kleiner Wert schneidet Lichter ab; mpv hält es ebenso. Preis: ein Bild, das sein Display nicht ausnutzt, wird etwas dunkler als nötig | ja, eine Zeile in `HdrMetadata::peak_nits` |
| 2026-11-17: gemischt wird auf den Werten des Ziels (gamma-kodiert bei `Unorm`), nicht in einem linearen Zwischenraum | Der Player hat eine Lage und braucht keinen; ein `Rgba16F`-Zwischenraum kommt mit der HDR-Ausgabe und dem Studio | ja |
| 2026-11-17: der Player bleibt beim Backend, das eframe wählt; DX12 nur mit `--imported` | Der Import braucht DX12, der Player hat aber noch keinen Hardware-Decoder; ein Wechsel des Backends ändert das gemessene Frame-Timing aus Phase 0 und gehört zur Entscheidung mit dem Decoder | ja, mit `takt/hardware-decode-vulkan-video-d3d` |
| 2026-11-17: Referenzbilder als PPM im Textformat (16 mal 8 Pixel), aus der CPU-Referenz erzeugt, im Repository | Eine Änderung der Farbrechnung zeigt sich als Diff von Bildern; kein Bildformat-Crate nötig; Punkte daraus sind zusätzlich gegen die Normen geprüft | ja |
