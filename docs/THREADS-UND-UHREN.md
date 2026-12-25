# Threads und Uhren

*Die Architekturentscheidung, die sich später nicht mehr ändern lässt.*

Dieses Dokument hält zwei Dinge fest, die in Phase 0 festgelegt werden und danach nur mit einem Umbau der halben Anwendung revidierbar sind: die Thread-Aufstellung und das Uhrenmodell.

---

## Table of content

  - [Das Zwei-Thread-Modell ist keine Anzahl](#das-zwei-thread-modell-ist-keine-anzahl)
  - [Die tatsächliche Thread-Aufstellung](#die-tatsaechliche-thread-aufstellung)
  - [Warum nicht ein Thread pro Modus](#warum-nicht-ein-thread-pro-modus)
  - [Warum mehr Threads schlechter sein können](#warum-mehr-threads-schlechter-sein-koennen)
  - [Die drei Uhren](#die-drei-uhren)
  - [Der Ankerpunkt und das Seqlock](#der-ankerpunkt-und-das-seqlock)
  - [Thread-Priorität und ihre Fallstricke](#thread-prioritaet-und-ihre-fallstricke)
  - [Der Ton der eigenen Pipeline](#der-ton-der-eigenen-pipeline)
  - [Invarianten](#invarianten)

---

## Das Zwei-Thread-Modell ist keine Anzahl

Die Formulierung „Zwei-Thread-Modell" ist irreführend, wenn man sie als Thread-Zahl liest. Sie beschreibt eine **Invariante über Klassen**:

> Es gibt genau **einen** hart-echtzeitfähigen Thread. Jeder andere Thread im Prozess darf ihn unter keinen Umständen warten lassen.

Alles Weitere folgt daraus. Wie viele Threads es insgesamt gibt, ist eine Optimierungsfrage; dass es genau einen unantastbaren gibt, ist eine Architekturfrage.

Der Grund für die Sonderstellung liegt im Unterschied der Fehlermodi:

| | Video | Audio |
|---|---|---|
| Arbeitseinheit | Frame | Puffer |
| Deadline bei 60 fps / 48 kHz mit 128 Samples | 16,6 ms | 2,7 ms |
| Deadline verpasst | Frame wird verworfen oder gedoppelt | **hörbares Knacken** |
| Bemerkt der Nutzer es? | selten | immer |
| Behebbar durch Nachliefern? | ja, das nächste Frame kommt | nein, der Moment ist vorbei |

Ein Video-Frame, das zwei Millisekunden zu spät kommt, sieht niemand. Ein Audio-Puffer, der zwei Millisekunden zu spät kommt, ist ein Xrun und knackt.

**Rust hilft hier nicht automatisch.** Speichersicherheit und Echtzeitfähigkeit sind verschiedene Eigenschaften. `Vec::push` kann reallozieren, `println!` nimmt ein Lock, `Mutex::lock` kann den Thread schlafen legen, `panic!` entrollt den Stack, und jede dieser Operationen ist in sicherem Rust erlaubt. Die Disziplin muss von außen kommen — im Fall von Takt über `assert_no_alloc` und über den Typ [`AudioClockWriter`](../crates/takt-clock/src/audio_master.rs), der dem Audio-Thread nur genau die eine erlaubte Operation anbietet.

---

## Die tatsaechliche Thread-Aufstellung

| Thread | Wer erzeugt ihn | Klasse | Deadline |
|---|---|---|---|
| Audio-Callback | **das Betriebssystem** — WASAPI, CoreAudio, PipeWire | hart-realtime | Puffergröße / Abtastrate |
| Demux | wir, **in einem eigenen Prozess** (`takt-demux-helper`, einer je Datei, [PROCESSES.md](PROCESSES.md)): dort ein Haupt-Thread, der parst und in den Ring schreibt, und einer, der nur die Steuer-Pipe liest | soft | keine, nur Durchsatz; ein Herzschlag je Lesevorgang und Paket, sonst beendet ihn der Watchdog nach 5 s |
| Hilfsprozess-Wächter (`takt-ipc-stdout`, `takt-ipc-stderr`, `takt-ipc-watchdog`) | wir, je Hilfsprozess drei im Hauptprozess | soft | keine; sie schlafen in einem Lesevorgang bzw. wachen alle 250 ms auf |
| Decode | wir, **in einem eigenen Prozess** (`takt-decode-helper`, einer je Videostream, [PROCESSES.md](PROCESSES.md)): dort ein Haupt-Thread, der Pakete annimmt und Bilder in den Ring schreibt, einer für die Steuer-Pipe, und der Thread-Pool von libavcodec bzw. dav1d (so viele wie Kerne) | soft | Durchsatz; ein Herzschlag je Paket und Bild |
| Player-Hüter (`takt-player-tend`) | wir, einer je Fenster: sieht alle 100 ms nach und macht einen Durchgang ohne Bild, wenn die Oberfläche seit 0,5 s keinen hatte (minimiertes Fenster): eine Datei, die geöffnet wurde, spielt, fällige Bilder werden abgeholt und ungesehen zurückgegeben, das Ende eines Eintrags geht zum nächsten. Player und Hüter teilen ein Schloss, der Hüter läuft nie neben einem Durchgang der Oberfläche | soft | keine; normale Priorität |
| Geräte-Schließer (`takt-sound-retire`) | wir, je verlorenem oder stummem Gerät einer, kurzlebig: schließt den alten Stream. `cpal` wartet dabei unter WASAPI auf den Thread des Geräts, und ein Treiber, der hängt, hielte sonst die Oberfläche fest | keine | keine; endet mit dem Schließen |
| Ton-Füller (`takt-sound-feed`, nur mit dem `SoftwareBackend`) | wir, je geöffneter Datei einer: füllt alle 5 ms den Ring des Geräts mit dem dekodierten Ton, auch wenn die Oberfläche keinen Durchgang macht (Abschnitt „Der Ring als Zeitachse“) | soft | Vorrat des Rings (0,5 s); normale Priorität |
| Decoder-Pumpe (`takt-decode-pump`, nur mit dem `SoftwareBackend`) | wir, je geöffneter Datei einer im Hauptprozess: reicht Pakete vom Demuxer zum Decoder, kopiert die Bilder aus dem geteilten Speicher in den `FramePool` und reicht sie über einen Kanal weniger Frames an den Render-Thread, dessen `next_frame` nie wartet | soft | Durchsatz; normale Priorität (offen: die Echtzeitpriorität des Füll-Threads) |
| Öffnen der eigenen Pipeline (`takt-open`) | wir, je Öffnen einer, kurzlebig: startet die Hilfsprozesse (Demuxer, Decoder, bei einer Tonspur der für den Ton) und liest die Stream-Tabelle, damit das Fenster nicht wartet | soft | keine |
| Schnitt (`takt-cut`) | wir, je Lesen der Keyframes und je Export einer: wartet auf `ffprobe` bzw. `ffmpeg` ([PROCESSES.md](PROCESSES.md)), dazu zwei, die dessen Ausgaben lesen | Batch | keine |
| GPU-Submission | wir | soft, framegebunden | Bildwiederholrate |
| mpv-Render (`takt-mpv-render`, nur mit dem `MpvBackend` der Phase 0) | wir, je Backend einer | soft, framegebunden | die Frist von mpv: 200 ms je Bild |
| mpv-Probe (`takt-mpv-probe`, nur mit dem `MpvBackend`) | wir, je Backend einer: fragt mpv einmal je Durchlauf des Fensters nach der Position (Anker der Uhr) und alle paar Durchläufe nach den Zählern; das Fenster stößt es nur an und wartet nicht | soft | keine: wartet der Kern (er antwortet nicht, solange libass Untertitel zeichnet), läuft die Uhr vom letzten Anker weiter |
| mpv-Fragen (`takt-mpv-desk`, nur mit dem `MpvBackend`) | wir, je Backend einer: fragt mpv, was das Fenster nur ab und zu braucht (Spurliste, wo ein Sprung gelandet ist, Farbe der Datei), und setzt den Vorlauf der Bilder; das Fenster nimmt die Antwort, die da ist, und wartet nicht | Batch | keine: eine Antwort von vor einem Sprung, einem Spurwechsel oder einer anderen Datei wird verworfen |
| UI | die Fensterbibliothek, meist der Haupt-Thread | soft | Bildwiederholrate |
| Offline-Render-Pool | wir, ab Phase 3 | Batch | keine |
| Encoder | wir, ab Phase 2 | Batch bis soft | bei Live-Streams die Ausgaberate |

Zwei Punkte daran werden regelmäßig missverstanden.

**Der Audio-Thread ist nicht unser Thread.** Wir erzeugen ihn nicht, wir konfigurieren ihn nicht, und wir können seine Deadline nicht verhandeln. Das Audio-Subsystem ruft uns auf *seinem* Thread auf, mit *seiner* Puffergröße und *seiner* Priorität. Wir erben die Bedingungen und müssen sie einhalten. Das ist der Grund, warum die Kommunikation zur Uhr über einen wartefreien Kanal laufen muss und nicht über einen Mutex: wir können nicht entscheiden, dass wir „diesmal kurz warten".

**Die Modi sind Zustände, keine Threads.** Dazu der nächste Abschnitt.

---

## Warum nicht ein Thread pro Modus

Der Gedanke, jedem Modus — Player, Studio, Editor, DAW — einen eigenen Thread zu geben, klingt nach saubererer Trennung. Er ist aber eine Kategorienverwechslung:

* Threads sind **gleichzeitige Arbeitslasten**.
* Modi sind **einander ausschließende Zustände** der Anwendung.

Zu jedem Zeitpunkt gibt genau eine Uhr den Takt vor. Zwei gleichzeitig laufende Modus-Uhren bedeuten zwei Antworten auf die Frage „welche Zeit ist jetzt" — und die Fehler, die daraus entstehen, sind praktisch nicht auffindbar, weil sie sich als sporadisches Ruckeln oder als Drift zeigen, nicht als Absturz.

Was tatsächlich parallel läuft, ist eine **Rollen**-Aufteilung: eine Quelle liest, ein Decoder dekodiert, ein Renderer stellt dar, ein Encoder schreibt. Diese Rollen existieren in allen Modi; nur ihre Verschaltung und ihre Taktquelle ändern sich.

Ein Modus wird deshalb in Takt nicht durch einen Thread abgebildet, sondern durch:

1. die aktive [`Clock`](../crates/takt-clock/src/lib.rs)-Implementierung,
2. die Verschaltung des Node-Graphen,
3. welche Subsysteme überhaupt hochgefahren sind.

Genau daraus folgt der Ressourcenvorteil des Player-Modus: Encoder- und Capture-Subsysteme existieren dort nicht, statt untätig Threads zu belegen.

---

## Warum mehr Threads schlechter sein koennen

Für Realtime-Arbeit ist ein zusätzlicher Thread nicht neutral, sondern hat Kosten:

* **Scheduling-Jitter.** Jeder Thread ist ein weiterer Kandidat für Verdrängung durch den Betriebssystem-Scheduler. Bei einer 2,7-ms-Deadline ist eine Verdrängung von 1 ms bereits fatal.
* **Cache-Verdrängung.** Threads, die auf verschiedenen Kernen dieselben Daten anfassen, erzeugen Cache-Line-Bouncing. Das ist bei Audio-Puffern besonders teuer, weil sie klein und heiß sind.
* **Synchronisationspunkte.** Jede Thread-Grenze braucht einen Kanal, und jeder Kanal ist eine Stelle, an der Latenz und Fehler entstehen.
* **Nicht-Determinismus in Tests.** Ein Fehler, der nur bei einer bestimmten Verschränkung auftritt, ist um Größenordnungen teurer zu finden.

Die Regel lautet also nicht „so viele Threads wie Kerne", sondern: **so wenige Threads wie möglich, und genau einer davon ist heilig.**

---

## Die drei Uhren

Alle Modi arbeiten gegen denselben Trait, [`Clock`](../crates/takt-clock/src/lib.rs). Der Rest der Pipeline weiß nicht, in welchem Modus er läuft.

```rust
pub trait Clock: Send + Sync {
    fn kind(&self) -> ClockKind;
    fn now(&self) -> Timestamp;
    fn until_nanos(&self, pts: Timestamp) -> i64;   // negativ = zu spät
    fn may_drop(&self) -> bool;
    fn is_due(&self, pts: Timestamp, tolerance_nanos: i64) -> bool { ... }
}
```

| Implementierung | Modus | Taktquelle | `may_drop` |
|---|---|---|---|
| `AudioMasterClock` | Player, DAW | Audio-Wiedergabeposition, zwischen Callbacks interpoliert | `true` |
| `WallClock` | Studio | monotone Systemuhr | `true` |
| `TimelineClock` | Editor | explizit gesetzte Position | **`false`** |

Im Player hat die `AudioMasterClock` zwei mögliche Ankerquellen, je nachdem, was spielt ([`apps/takt-player/src/session.rs`](../apps/takt-player/src/session.rs)):

| Was spielt | Wer den Ton ausgibt | Anker der Uhr |
|---|---|---|
| Testbild (`NullBackend`) | `takt-audio` über cpal | abgespielte Samples aus dem Audio-Callback, in einer `SeekableClock` für Sprünge und Pause |
| Datei (`MpvBackend`) | mpv auf seinem eigenen Gerät | mpvs Tonposition (`audio-pts`) in Mikrosekunden, einmal je Durchlauf der Anzeige veröffentlicht; Sprung und Pause macht mpv, die Uhr folgt |

Beides ist dieselbe Uhr mit demselben Seqlock-Anker, nur der Schreiber ist ein anderer: der Audio-Callback oder der Thread `takt-mpv-probe`, den das Fenster einmal je Durchlauf anstößt, mpv nach der Tonposition zu fragen (nicht der Thread `takt-mpv-render`, der die Bilder rendert, und nicht das Fenster selbst: eine Frage an den Kern wartet, solange libass zeichnet, bei einer teuren Untertiteldatei bis 150 ms). Die beiden Fälle sind die Varianten eines Enums. Eine `Session` hält also genau eine Uhr und einen Tonpfad; eine Datei zu öffnen ersetzt die Variante, und die alte Uhr samt Gerät endet mit ihr (Invariante 3). Dass der Anker im zweiten Fall nicht aus dem Audio-Callback kommt, ist die Grenze von Phase 0: mpv ist hier der Tonpfad, und zwischen zwei Durchläufen rechnet die Uhr mit der Systemuhr weiter, höchstens 100 ms.

`may_drop` ist die eigentliche Trennlinie. Sie unterscheidet nicht Taktquellen, sondern **Datenflussrichtungen**:

* Player und Studio **schieben** Frames. Die Uhr läuft weiter, ob der Renderer fertig ist oder nicht. Wer zu spät kommt, fällt weg. Latenz schlägt Qualität.
* Der Editor **zieht** Frames. Die Position steht, bis jemand sie ändert. Der Renderer darf sich Zeit nehmen. Qualität schlägt Latenz — ein übersprungenes Frame im Export ist ein Fehler, kein Kompromiss.

Ein einziger Boolean-Wert trägt hier den ganzen Unterschied zwischen einem Player und einem Schnittprogramm. Das ist der Grund, warum eine gemeinsame Pipeline-Abstraktion über alle Modi zwangsläufig für alle schlecht wird: sie müsste diesen Unterschied verwischen.

---

## Der Ankerpunkt und das Seqlock

Die Audio-Master-Uhr steht vor einem konkreten Problem: der Audio-Callback läuft grob — bei 480 Samples und 48 kHz alle 10 ms. Der Renderer braucht die Position feiner, nämlich zu jedem Bildschirmdurchlauf, also zu einem beliebigen Zeitpunkt zwischen zwei Callbacks.

Die Lösung ist ein **Anker**: der Audio-Thread hinterlegt „bei Systemzeit T waren N Samples abgespielt". Der Renderer liest den Anker und rechnet mit der monotonen Systemuhr auf jetzt weiter.

```
Audio-Thread                          Render-Thread
     |                                      |
     | publish(samples=480, nanos=10ms)     |
     |------------> [AnchorCell] <----------- load()
     | (wartefrei)                          | (interpoliert auf jetzt)
```

Zwei Werte müssen dabei **gemeinsam konsistent** gelesen werden. Zwei unabhängige `AtomicU64` erlauben einen zerrissenen Lesevorgang: neue Sample-Zahl mit altem Zeitstempel, was einen Sprung in der interpolierten Position ergibt — genau die Art Ruckeln, die man nie erklären kann.

Ein `Mutex` löst das, verletzt aber die Invariante des Audio-Threads. „Meist frei" ist bei einer harten Deadline keine Zusage.

Die Antwort ist ein **Seqlock**:

* Der Schreiber erhöht einen Zähler auf ungerade, schreibt beide Werte, erhöht auf gerade. Er blockiert nie und wartet nie.
* Der Leser merkt sich den Zähler, liest, prüft den Zähler erneut. Bei Abweichung oder ungeradem Wert wiederholt er.

Der ungerade Zustand hält nur zwei Speicherzugriffe lang, ein Wiederholversuch ist entsprechend selten und immer kurz. Der Aufbau kommt ohne `unsafe` aus, weil beide Nutzdaten selbst Atomics sind — das Seqlock schützt nicht den *Zugriff*, sondern nur die *Zusammengehörigkeit*. Implementierung und Nebenläufigkeitstest: [`crates/takt-clock/src/anchor.rs`](../crates/takt-clock/src/anchor.rs).

**Eine Falle darin, die ARM64 in der CI tatsächlich auslöste:** `Release` auf dem Zähler-Store und `Acquire` auf dem Zähler-Load reichen nicht aus. Eine einzelne `Release`-Operation garantiert nur, dass alles *davor* sichtbar wird, bevor sie selbst sichtbar wird — sie verhindert nicht, dass *nachfolgende* `Relaxed`-Stores vor sie hochwandern. Symmetrisch beim `Acquire`-Load. x86 ordnet durch sein starkes Speichermodell (TSO) ohnehin kaum um, weshalb der Fehler dort unsichtbar blieb; auf Apple Silicon (ARM64) riss der Lesevorgang tatsächlich. Behoben mit einem expliziten `fence(Release)` zwischen dem ungeraden Zählerstand und den beiden Datenschreibvorgängen, und einem `fence(Acquire)` zwischen den beiden Datenlesevorgängen und dem zweiten Zählercheck — ein Fence erzwingt die volle Ordnung, statt sie stillschweigend von einer Einzeloperation zu erhoffen.

**Die Extrapolation ist begrenzt.** Bleibt der Anker länger aus als etwa zwei Callback-Perioden, wird nicht weiter interpoliert. Ein alter Anker bedeutet, dass der Audio-Thread ins Stocken geraten ist; eine weiter extrapolierte Position wäre eine Behauptung ohne Grundlage. Stattdessen bleibt die Uhr stehen, und `anchor_age_nanos()` macht das Problem in der Diagnoseanzeige sichtbar.

---

## Thread-Prioritaet und ihre Fallstricke

Der Audio-Thread braucht erhöhte Priorität. Das ist plattformabhängig und schlägt in der Praxis regelmäßig fehl:

| Plattform | Mechanismus | Typischer Fehlschlag |
|---|---|---|
| Windows | `AvSetMmThreadCharacteristics` mit `"Pro Audio"` | funktioniert meist; Energiesparprofile untergraben es |
| Linux | `SCHED_FIFO` über `pthread_setschedparam` | **braucht `CAP_SYS_NICE` oder eine Regel in `limits.conf`** — auf einer nicht vorbereiteten Installation schlägt es fehl |
| macOS | Thread Time Constraint Policy | eigene API, andere Semantik |

Der Linux-Fall ist der klassische „funktioniert bei mir": auf einem für Audio konfigurierten Arch läuft es, auf einem Standard-Ubuntu nicht. Wer das nicht bemerkt, sucht die Ursache von Xruns wochenlang im eigenen Code.

**Regel für Takt:** Priorität anfordern, Fehlschlag *erkennen*, dem Nutzer sichtbar melden, und mit normaler Priorität weiterlaufen. Niemals stumm scheitern, und niemals abbrechen.

---

## Der Ton der eigenen Pipeline

Stand 2026-12-24: die Bausteine liegen in `takt-audio`, `takt-clock` und `takt-decode`; der Player spielt damit den Ton einer Spur (`apps/takt-player/src/sound.rs`, unten „Im Player“).

**Wer rechnet was.** Der Callback rechnet nichts Neues: er nimmt fertige Frames aus dem Ring. Gemischt und umgetastet wird davor, im Thread, der den Ring füllt (`takt_audio::convert`). Beide Werkzeuge werden einmal angelegt und allokieren danach nicht mehr (Test unter `AllocDisabler`).

| Baustein | Was er tut | Festgelegt |
|---|---|---|
| `Mixer` | bringt 1 bis 8 Kanäle der Spur auf die Kanäle des Geräts | Mehrkanal auf Stereo nach ITU-R BS.775: Center und Surround mit -3 dB auf beide Seiten, der LFE-Kanal entfällt. Die Summe ist normalisiert, damit Vollaussteuerung auf allen Kanälen nicht übersteuert; 5.1 klingt dadurch leiser als seine beiden vorderen Kanäle allein. Mono geht mit vollem Pegel auf beide Seiten. Ein Gerät mit mehr Kanälen bekommt den Stereo-Downmix vorn, der Rest bleibt still. Beides ist eine vorläufige Entscheidung (2026-12-24), keine Messung. |
| `Resampler` | tastet auf die Rate des Geräts um | gefenstertes Sinc (Kaiser), 64 Stützstellen beim Hochtasten, mehr beim Heruntertasten. Die Position in der Eingabe ist ein ganzzahliger Bruch: die Zahl der Ausgabe-Frames ist exakt, wie lange es auch läuft und wie die Eingabe auch gestückelt ist, und es gibt keine Drift gegen die Uhr. |

**Der Ring als Zeitachse.** Ein Callback, der bloß spielt, was im Ring liegt, verschiebt nach jedem Unterlauf allen späteren Ton gegen die Uhr, denn die Uhr (und mit ihr das Bild) läuft weiter. Mit einem Tor (`OutputCallback::gate`, `takt_audio::Gate`) gehört Frame `n` des Rings zur Geräteposition `start + n`: nach einem Unterlauf werden die Frames verworfen, deren Platz vorbei ist (`OutputStats::late_frames`), und der Ton danach sitzt wieder richtig. Das Tor ist drei Atomics, kein Lock.

**Sprung und Pause.** Ton kann nicht „jetzt“ beginnen, sondern mit dem ersten Frame, den der Callback nach dem Sprung nimmt. Darum zwei Schritte:

1. Tor schließen (`Gate::close`): der Callback spielt Stille und leert den Ring einmal; die Medienuhr hält die Zielposition (`SeekableClock::hold`).
2. Sobald der Ring geleert ist (`Gate::is_flushed`), den Ton der neuen Stelle schreiben und das Tor öffnen (`Gate::open`). Der Callback meldet die Geräteposition des ersten Frames (`Gate::started_at`), und `SeekableClock::release_at` lässt die Medienuhr genau dort weiterlaufen (plus die Latenz des Geräts).

Bild und Ton hängen danach an derselben Zählung von Frames, nicht daran, wann zwei Threads zufällig nachgesehen haben.

„Vom Nutzer pausiert“ (`set_paused`, `is_paused`) und „wartet auf den Ton“ (`hold`, `is_holding`) sind zwei getrennte Zustände der Uhr; sie läuft nur, wenn keiner von beiden hält. Eine Pause während eines Sprungs bleibt über `release_at` hinaus bestehen, und „Weiter“ während eines Sprungs startet die Uhr nicht vor dem Ton.

**Wie genau ein Sprung trifft.** Der Ton-Decoder schneidet weg, was vor dem Ziel liegt (`AudioDecoder::skip_before`), so genau, wie der Container die Zeit eines Blocks nennt: auf das Sample, wo ein Tick ein Sample ist (MP4), auf die Millisekunde in Matroska (bis zu 48 Frames bei 48 kHz).

**Im Player.** Ein Thread je geöffneter Datei (`takt-sound-feed`, normale Priorität) reicht alle 5 ms die dekodierten Blöcke an `Feed` (`sound.rs`), das sie mischt, umtastet und an ihren Platz auf der Zeitachse legt; die Sitzung tut dasselbe je Bild. Der Thread ist nötig, weil ein minimiertes Fenster unter Windows keinen Durchgang der Oberfläche bekommt: wer nur zuhört, hörte sonst nach einer halben Sekunde nichts mehr. Beide halten dasselbe Schloss, um einen Durchgang und um einen Sprung samt neuem Start, damit kein Ton der alten Stelle auf die neue Zeitachse gerät. Der Ton kommt über einen Abgriff am Backend (`AudioTap`), den der Thread ohne das Backend hält. Was nur die Sitzung tun kann (die Uhr loslassen, den Tonpfad neu bauen), wartet auf ihren nächsten Durchgang. Frame 0 des Rings ist das Ziel des Starts; beginnt ein Block später, als der Ton davor endete, kommt Stille davor, beginnt er früher, verliert er seinen Anfang. Ein Loch in der Datei verschiebt so nichts, was danach kommt.

| Fall | Was geschieht |
|---|---|
| Öffnen, Sprung, Spurwechsel | Tor zu, Ton ab dem Ziel schreiben, ab 50 ms Vorrat (spätestens nach 250 ms) Tor auf; die Uhr hält das Ziel und läuft an der gemeldeten Geräteposition los |
| Pause | Tor zu; der Ring wird dabei geleert |
| Weiter | `Feed` hält die letzten 1,5 s, die es schrieb, und schreibt sie ab der Pausenstelle neu: nichts wird zweimal dekodiert. Reicht das nicht, springt die Sitzung an die Stelle |
| Ende der Spur | Tor zu, sobald der Ring leer gespielt ist: Stille danach zählt nicht als Aussetzer |
| Gerät verloren (der Strom meldet es: abgezogen, Host weg, Strom ungültig) | die Sitzung baut den Tonpfad neu: das Gerät, das das System jetzt nennt, eine neue Uhr auf der Stelle, an der die alte stand, der Ton ab dort wie nach einem Sprung. Pause und Lautstärke bleiben |
| Gerät antwortet nicht (kein Callback, kein Fehler) | die Uhr steht. Der nächste Start des Tons (Sprung, Weiter, Spurwechsel) gibt nach 500 ms auf, und die Sitzung baut den Tonpfad neu wie beim Verlust: kein späterer Start wartet noch einmal auf das tote Gerät |
| Zweiter Verlust binnen 10 s | kein dritter Versuch am Gerät: ein Thread an seiner Stelle setzt die Uhr, der Film läuft stumm weiter bis zur nächsten Datei |
| Datei ohne Ton, Spur „aus“ | das Tor bleibt zu, die Uhr läuft ohne Halten |

Der Ring fasst eine halbe Sekunde. Hängt die Oberfläche (Fenster wird gezogen, minimiert, verdeckt), füllt ihn der Thread weiter. Kommt auch der länger nicht dran (Rechner unter Last) oder der Decoder nicht nach, läuft der Ring leer und der Ton setzt aus; das Tor hält ihn danach an seinem Platz. Ein Start, der beginnt, während die Oberfläche steht, spielt seinen Ton, und die Uhr folgt ihm beim nächsten Durchgang; ein verlorenes Gerät wird erst dann ersetzt.

**Nur zuhören.** Bei minimiertem Fenster macht die Oberfläche keinen Durchgang. Der Player-Hüter (`takt-player-tend`, Tabelle oben) springt ein: er holt die fälligen Bilder ab und gibt sie ungesehen zurück, so bleibt die Pipeline im Takt, das Bild ist beim Wiederherstellen sofort da, und am Ende eines Eintrags beginnt der nächste der Playlist. Dekodiert wird dabei weiter, auch wenn niemand hinsieht. Was folgt, ist das Netz darunter, für den Fall, dass auch der Hüter keine Bilder holt (er konnte nicht starten, oder ein anderer Aufrufer des Backends holt nur den Ton). Holt niemand Bilder ab, stauen sie sich: im Decoder, in der Schlange zum Render-Thread und als Pakete in der Decoder-Pumpe, die für den Ton weiterliest (bis 512 Pakete und 32 MiB). Ist das voll und hat seit einer halben Sekunde niemand nach einem Bild gefragt, lässt die Pumpe Bilder aus, statt das Lesen und damit den Ton anzuhalten (`PipelineStats::unfetched`): ganze Bildgruppen, das jüngste wartende Schlüsselbild und was ihm folgt bleibt. Der Speicher bleibt so begrenzt, und der Ton spielt bis zum Ende der Datei. Kommt das Fenster zurück, überspringt der Player die alten Bilder (sie sind zu spät), und es geht ab dem Schlüsselbild weiter. Liegen die Schlüsselbilder weiter auseinander, als warten darf (oder gibt es nur eines am Anfang), kann nichts von selbst weitergehen: `SoftwareBackend::waits_for_keyframe` sagt es, und die Sitzung springt beim ersten Durchgang genau an die Stelle der Uhr. Dieser Sprung startet auch den Ton neu, ein kurzer Aussetzer; ein Sprung nur fürs Bild fehlt noch. Ohne Gerät (`TAKT_AUDIO=sim`, Tests) läuft derselbe Callback auf einem Thread in einen Puffer, den niemand hört: der Ton nimmt denselben Weg.

Gelesen wird die Datei, wie die Bilder Pakete brauchen. Liegt der Ton einer Stelle in der Datei hinter ihren Bildern (viele MP4 halten eine halbe Sekunde eines Stroms beisammen), liest der Decoder-Thread für ihn voraus und hält die Bild-Pakete, an denen er vorbeikommt: höchstens 512 und 32 MiB.

---

## Invarianten

Die Punkte, die ohne Diskussion gelten und in Reviews geprüft werden:

1. **Genau ein hart-echtzeitfähiger Thread.** Er wird vom Betriebssystem erzeugt, nicht von uns.
2. **Im Audio-Callback:** keine Allokation, kein Lock, kein Datei- oder Netzwerkzugriff, kein Logging, kein `panic!`. `assert_no_alloc` bleibt aktiv, auch im Release-Build der Entwicklungsversionen: `takt-player` setzt `AllocDisabler` als globalen Allokator, und `OutputCallback::fill` ([`crates/takt-audio/src/callback.rs`](../crates/takt-audio/src/callback.rs)) läuft unter dem Wächter; das Crate ist ohne `disable_release` eingebunden.
3. **Genau eine Uhr ist aktiv.** Der Moduswechsel tauscht die Uhr, er startet keine zweite. Im Player ist das die `Session`: Testbild oder Datei, ein Enum, eine Uhr (Test `a_file_swaps_the_clock_and_the_test_picture_swaps_it_back`).
4. **Zeitstempel sind niemals `f64`.** Immer `Timestamp` mit rationaler Basis. Gleitkomma ausschließlich zur Anzeige, und das Ergebnis fließt nie in eine Rechnung zurück.
5. **Kommunikation zum Audio-Thread ausschließlich wartefrei:** Atomics, Seqlock, lock-freie SPSC-Ringpuffer. Der Ring für die Samples: [`crates/takt-audio/src/ring.rs`](../crates/takt-audio/src/ring.rs) (eigene Umsetzung statt `rtrb`, die Slots sind `AtomicU32`, damit kein `unsafe` nötig ist).
6. **Zähler statt Protokoll.** Der Audio-Thread schreibt Zahlen, die ein anderer Thread ausliest und ausgibt.
7. **`takt-audio` und `takt-clock` kennen keine Modi.** Sie kennen Puffer und Anker. Welcher Modus sie füllt, ist ihnen gleichgültig.

Wachsende Quellen (eine Datei oder ein Strom, der beim Abspielen noch länger wird) ändern an den Uhren nichts: Siehe [SOURCES.md](SOURCES.md), „Wachsende Quellen im Player“.
