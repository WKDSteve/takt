# Protokoll der KI-Dienste

Stand: Version 1 (`AISV`, 1). Gebaut ist der Rahmen: das Protokoll, der Client in takt, das Gerüst für einen Dienst
und ein Dienst ohne Modell (`takt-ai-null`). Ein echtes Modell gibt es noch nicht, und nichts hier ruft eines auf.

Ein KI-Dienst ist ein eigenes Programm (Zone 3): eigene Laufzeit, eigenes Modell, eigene Lizenz. takt startet ihn als
Hilfsprozess und spricht mit ihm wie mit jedem Hilfsprozess (`takt-ipc`, [PROCESSES.md](PROCESSES.md)): eine Pipe für
die Steuerung, Shared Memory für die Daten, Watchdog und Byte-Grenzen um den Prozess, dazu die Sandbox des
Betriebssystems. Dieses Dokument beschreibt, was darüber hinaus für KI-Dienste gilt, so genau, dass ein Dienst in
einer anderen Sprache ohne eine Zeile von takt auskommt. In Rust nimmt ein Dienst das Crate `takt-ai`
(`Apache-2.0 OR MIT`): `takt_ai::serve::run` ist der ganze Rahmen, der Dienst selbst eine Implementierung von
`Service`.

## Grundsätze

1. **Nie ungefragt.** takt startet keinen Dienst und gibt keinen Auftrag von selbst. Beides geschieht nur auf
   ausdrücklichen Wunsch; heute ist das die Option `takt-player --ai-null`, Standard aus.
2. **Fremde Daten.** Alles, was ein Dienst schickt, wird geprüft wie Bytes aus einer Datei: jede Länge, jede Zahl,
   jeder Zeitstempel, jeder Text. Ein Text stammt aus einem Modell und wird nie ungeprüft gezeigt.
3. **Kein stilles Degradieren.** Ein Auftrag, der nicht zu Ende kam, gilt nie als fertig. Fällt der Dienst aus,
   werden seine bisherigen Teilergebnisse verworfen, und der Grund steht im Zustand. Was die Sandbox nicht hält und
   was der Dienst braucht, steht ebenfalls dort.
4. **Kein automatischer Neustart.** Ein Dienst, der weg ist, bleibt weg, bis der Mensch ihn wieder startet.
5. **Zeit ist rational.** Jede Zeit ist ein Tick-Wert mit Zeitbasis, nie eine Gleitkommazahl.

## Der Rahmen von takt-ipc

Der Dienst erbt stdin, stdout und einen Speicherbereich. stdin und stdout tragen Rahmen in beide Richtungen, der
Speicherbereich einen Ring, in den der Dienst schreibt. Alle Zahlen sind Little-Endian.

```text
Rahmen       Länge der Nutzlast u32 | Art u16 | 0 u16 | seq u32 | Nutzlast
Record       Länge u32 | Prüfwort u32 | Nutzlast | Auffüllung auf 8 Bytes
```

Den Aufbau des Rings (Kopf, Zähler, Prüfwort, Herzschlag) beschreibt `crates/takt-ipc/src/ring.rs`, den Handshake
`crates/takt-ipc/src/message.rs`. Daraus benutzt ein KI-Dienst diese Arten:

| Art | Name | Richtung | Nutzlast |
|---|---|---|---|
| 1 | `HELLO` | beide, als erster Rahmen | `TAKT` u32, Protokoll u16 (1), Anwendung 4 Bytes (`AISV`), Version u16 (1) |
| 2 | `PROGRESS` | Dienst an takt | erledigt u64, gesamt u64 (0 = unbekannt); `seq` ist der Auftrag |
| 3 | `FAULT` | Dienst an takt | Code u32, Text; beendet den Dienst (siehe Fehler) |
| 4 | `CANCEL` | takt an Dienst | leer; `seq` ist der Auftrag |
| 5 | `BYE` | takt an Dienst, Dienst antwortet gleich | leer |
| 6 | `CONFINED` | Dienst an takt, direkt nach `HELLO` | Schichten der Sandbox u32; davor darf ein `FAULT` stehen, der sagt, warum weniger hält als verlangt (er beendet nichts) |

Ein Text ist seine Länge als u16 und so viele Bytes UTF-8.

## Version und Fähigkeiten

Die Version steht im `HELLO`: Anwendung `AISV`, Version 1. Beide Seiten lehnen eine andere Version ab; takt nennt
dann beide Zahlen (`protocol version 2, this build speaks 1`) und startet den Dienst nicht. Es gibt kein
Aushandeln und keinen Rückfall auf eine ältere Version.

Die Version steigt nur, wenn eine ältere Seite etwas falsch lesen würde. Was sich ohne das ergänzen lässt, kommt
über die Beschreibung des Dienstes: ein neues Bit bei den Aufträgen oder beim Bedarf.

## Beschreibung (`DESCRIBE`, Art 256)

Der erste Rahmen des Dienstes nach dem Handshake, genau einmal, `seq` 0. Kommt er nicht innerhalb von 10 s, wird der
Dienst beendet.

```text
Version des Dienstes u32 | Aufträge u32 | Bedarf u32 | Name (Text, 1 bis 64 Bytes, druckbares ASCII)
```

| Bit | Auftrag | Ergebnis |
|---|---|---|
| 0 | Marker | Marker |
| 1 | Szenenwechsel | Szenenwechsel |
| 2 | Untertitel | Untertitel-Zeilen |
| 3 | Transkript | Transkript-Abschnitte |
| 4 | Bildmasken | Bildmasken |

Ein Auftragsbit, das takt nicht kennt, wird ignoriert: einen Auftrag ohne Namen gibt takt nie.

| Bit | Bedarf |
|---|---|
| 0 | Grafikprozessor |
| 1 | Netz |
| 2 | Dateien außer dem, was takt übergibt (ein Modell auf der Platte) |

Der Bedarf ist eine Aussage des Dienstes, keine Erlaubnis: takt gewährt nichts davon von selbst und zeigt ihn im
Zustand. Ein Bedarfsbit, das takt nicht kennt, ist ein Protokollfehler; einen Bedarf, den takt nicht benennen kann,
könnte es dem Menschen nicht zeigen.

## Auftrag (`START`, Art 257)

Von takt an den Dienst. Die `seq` des Rahmens ist die Nummer des Auftrags (ab 1, aufsteigend); alles, was der Dienst
zu diesem Auftrag schickt, trägt sie.

```text
Auftrag u16 (1 Marker, 2 Szenenwechsel, 3 Untertitel, 4 Transkript, 5 Bildmasken) | 0 u16 | Anfang (Zeit) | Ende (Zeit)
```

Es läuft ein Auftrag zur Zeit. takt gibt den nächsten erst, wenn der laufende beendet ist, und fragt nie nach einem
Auftrag, den der Dienst nicht angeboten hat.

Der Auftrag nennt nur Art und Zeitabschnitt. Wie ein Dienst an Bild und Ton kommt, legt Version 1 noch nicht fest;
der Dienst ohne Modell braucht beides nicht. Das kommt mit dem ersten echten Dienst (`takt/ki-dienst-whisper-untertitel`)
und wird, wenn es die Records oder Rahmen ändert, eine neue Version.

## Zeit

```text
Zeit         Ticks i64 | Zähler u32 | Nenner u32        (16 Bytes)
```

Die Zeit ist `Ticks * Zähler / Nenner` Sekunden. Zähler und Nenner liegen zwischen 1 und 2^31 - 1; der kleinste
i64-Wert ist als Tick-Wert nicht erlaubt. Ein Abschnitt (Anfang, Ende) endet nie vor seinem Anfang, auch nicht über
zwei verschiedene Zeitbasen hinweg.

## Ergebnisse (Records im Ring)

Jedes Ergebnis ist ein Record, in der Reihenfolge, in der der Dienst es findet. Der letzte Record eines Auftrags ist
sein Ende. So steht das Ende sicher hinter dem letzten Ergebnis, und ein gescheiterter oder abgebrochener Auftrag
endet auf demselben Weg wie ein fertiger.

```text
Kopf         Typ u8 | 0 | 0 | 0 | Auftrag u32                                        (8 Bytes)

1 Untertitel   Kopf | Anfang | Ende | Text
2 Marker       Kopf | Zeit | Art u8 (1 Notiz, 2 Kapitel, 3 Hervorhebung) | 0 | 0 | 0 | Beschriftung
3 Szene        Kopf | Zeit | Sicherheit u16 (0 bis 1000, Tausendstel) | 0 | 0
4 Transkript   Kopf | Anfang | Ende | Sprecher u32 | hat Sprecher u8 (0 oder 1) | 0 | 0 | 0 | Text
5 Maske        Kopf | Zeit | Breite u32 | Höhe u32 | Breite * Höhe Bytes
6 Ende         Kopf | Anzahl u64 | Code u32 | Ausgang u8 (0 fertig, 1 abgebrochen, 2 gescheitert) | 0 | 0 | 0 | Text
```

Grenzen, jede vor der Verwendung geprüft:

| Feld | Grenze |
|---|---|
| Text einer Untertitel-Zeile, eines Transkript-Abschnitts | 1 bis 4096 Bytes; Zeilenumbruch (LF) erlaubt, sonst kein Steuerzeichen |
| Beschriftung eines Markers | 1 bis 256 Bytes, eine Zeile, kein Steuerzeichen |
| jeder Text | keine versteckten Zeilenumbrüche (U+2028, U+2029) und keine Zeichen, die die Leserichtung umkehren oder einkapseln (U+202A bis U+202E, U+2066 bis U+2069) |
| Zeit eines Ergebnisses (bei Abschnitten der Anfang) | im Abschnitt des Auftrags, Anfang und Ende eingeschlossen |
| Sicherheit eines Szenenwechsels | 0 bis 1000 |
| Sprecher | nur mit „hat Sprecher“ 1; sonst muss die Nummer 0 sein |
| Maske | Seiten 1 bis 8192; genau Breite * Höhe Bytes, ein Byte je Pixel, zeilenweise von oben, 0 = gehört nicht dazu, 255 = gehört dazu |
| Record | höchstens 4 MiB (eine Maske bis 2048 x 2048); der Ring fasst 8 MiB |
| Ergebnisse eines Auftrags | höchstens 65 536, zusammen höchstens 256 MiB (als Records gezählt) |
| Dauer eines Auftrags | höchstens 10 Minuten |
| Text eines gescheiterten Auftrags | höchstens 1024 Bytes; Steuerzeichen werden vor der Anzeige ersetzt |
| reservierte Bytes | 0 |

Die Zahlen der letzten vier Zeilen sind die Vorgaben von takt (`takt_ai::Options`), keine Eigenschaft des Formats.

Die Anzahl im Ende ist die Zahl der Ergebnisse, die der Dienst zu diesem Auftrag geschrieben hat. takt zählt mit;
stimmen die Zahlen nicht überein, ist das ein Protokollfehler. Ein Ende „fertig“ oder „abgebrochen“ trägt Code 0 und
einen leeren Text.

In takt sind die Ergebnisse Typen von `takt-core` (`takt_core::ai`: `SubtitleCue`, `Marker`, `SceneChange`,
`TranscriptSegment`, `ImageMask`). Ihre Konstruktoren prüfen dieselben Grenzen; ein Wert dieser Typen kann ohne
zweiten Blick gezeigt und gespeichert werden.

## Fortschritt und Abbruch

Solange ein Auftrag läuft, darf der Dienst `PROGRESS` mit dessen `seq` schicken, höchstens einige Male pro Sekunde:
takt liest die Pipe einmal je Durchlauf seiner Oberfläche und beendet einen Dienst, bei dem sich mehr als 1024
ungelesene Rahmen stauen (das Gerüst `takt_ai::serve` lässt höchstens zehn pro Sekunde hinaus). Pipe und Ring sind zwei Wege: ein
Fortschritt darf nach dem Ende seines Auftrags ankommen und wird dann ignoriert. Ein Fortschritt zu einem Auftrag,
den es nie gab, ist ein Protokollfehler.

takt bricht mit `CANCEL` und der `seq` des Auftrags ab. Der Dienst hört auf, schreibt das Ende mit Ausgang
„abgebrochen“ und wartet auf den nächsten Auftrag. War das Ende schon unterwegs, gilt es: der Auftrag ist dann
fertig, und der Dienst ignoriert das verspätete `CANCEL`. Ein Ende „abgebrochen“, das niemand verlangt hat, ist ein
Protokollfehler. Die Ergebnisse eines abgebrochenen Auftrags verwirft takt.

## Fehler

| Was geschieht | Folge |
|---|---|
| Der Dienst kann einen Auftrag nicht erledigen | Ende mit Ausgang „gescheitert“, Code und Text. Die Teilergebnisse werden verworfen, der Dienst läuft weiter und nimmt den nächsten Auftrag. |
| Andere Version im Handshake | Kein Start. Die Meldung nennt beide Versionen. |
| Keine Beschreibung in 10 s, unbekannter Bedarf, Name mit anderen Zeichen | Der Dienst wird beendet, kein Start. |
| Etwas, das nicht das Protokoll ist: unbekannter Typ, falsche Länge, verletzte Grenze, falsche Anzahl, Zeit außerhalb des Auftrags, Record ohne laufenden Auftrag oder zu einem anderen Auftrag, unbekannter Rahmen | Der Dienst wird beendet. |
| Ein `FAULT` auf der Pipe | Der Dienst wird beendet; Code und Text sind der Grund. Für einen Auftrag, der scheitert, ist das Ende im Ring der Weg, nicht `FAULT`. |
| Kein Herzschlag für 5 s (der Dienst hängt) | Der Watchdog beendet den Dienst. |
| Der Prozess endet von selbst (Absturz) | Der Grund ist sein Exit-Code und das Ende seiner Fehlerausgabe (gekürzt, Steuerzeichen ersetzt). |
| Ein Auftrag dauert länger als erlaubt oder hat mehr Ergebnisse als erlaubt | Der Dienst wird beendet. |

In jedem Fall, in dem der Dienst beendet wird oder endet: der laufende Auftrag ist vorbei, seine Teilergebnisse
werden verworfen, der Zustand zeigt `gone:` mit dem Grund, und jeder weitere Aufruf liefert denselben Grund. takt
startet den Dienst nicht von selbst neu.

## Sandbox

Jeder KI-Dienst startet mit der Sandbox von `takt-ipc` ([PROCESSES.md](PROCESSES.md)), mit höchstens 1 GiB Speicher
und ohne eigene Kindprozesse. Unter Windows hält ein eingeschränktes Token (nichts lässt sich über einen Namen
öffnen: keine Datei, kein Registry-Schlüssel, kein Socket), niedrige Integrität und ein Job; unter Linux
`no_new_privs`, Landlock und ein seccomp-Filter, soweit der Kernel sie hat. Der Dienst meldet nach dem Handshake,
welche Schichten wirklich halten (`CONFINED`), und takt zeigt genau das. Unter macOS hält das
Sandbox-Profil für reines Rechnen (keine Datei über einen Pfad, kein Socket, kein Programm); ein Speicherlimit gibt es
dort nicht.

Der Dienst ohne Modell braucht nichts außerhalb der Sandbox: er bekommt keine Datei, kein Bild, keinen Ton und kein
Netz. Ein Dienst mit Bedarf (Grafikprozessor, Modell auf der Platte, Netz) passt nicht in diese Sandbox. Wie er
trotzdem eingesperrt wird und wie takt vor dem Start zeigt, was er braucht und was wohin geht, entscheidet die Task
des ersten echten Dienstes; bis dahin startet takt keinen solchen Dienst.

## Zustand im Player

`takt-player --ai-null` startet `takt-ai-null` (liegt neben dem Player) und gibt ihm einen Auftrag: Marker für die
erste Minute. Der Dienst antwortet mit einem Marker alle zehn Sekunden. Das Diagnose-Overlay (F3) und der Bericht
(F4) zeigen dann die Zeile `ai`:

```text
ai          null 1, done, 6 results, restricted_token, low_integrity, job_ui, 6 markers kept
```

Name und Version des Dienstes, was er gerade tut (`idle`, `running markers 40 %`, `cancelling …`,
`done, N results`, `cancelled`, `failed: …`, `gone: …`), was ihn einsperrt, sein Bedarf, wenn er einen nennt, und
wie viele Marker der Player hält.
Konnte der Dienst nicht starten, steht dort `not started:` mit dem Grund. Ohne die Option gibt es die Zeile nicht,
und es läuft kein Dienst.

Die Marker werden in dieser Fassung nur gezählt und gehalten, nicht in der Zeitleiste gezeigt.

## Prüfen

- `cargo test -p takt-ai`: das Protokoll (jede Nachricht hin und zurück, jede Grenze), der Client gegen echte
  Prozesse: den Dienst ohne Modell und `takt-ai-probe`, eine Attrappe, die auf Wunsch hängt, abstürzt, die falsche
  Version spricht, bei der Anzahl lügt, flutet oder Ergebnisse zu Aufträgen schickt, die es nicht gibt.
- `takt_ai::fuzzing`: die Leseseite über beliebige Bytes; die normalen Tests lassen sie über beschädigte und
  zufällig veränderte Nachrichten laufen, das Fuzz-Ziel `ai_reader` ([fuzz/README.md](../fuzz/README.md)) über
  alles andere.
- Ein Dienst in einer anderen Sprache prüft sich gegen `takt-ai-probe all`: dessen Bytes sind die Referenz für jede
  Art von Ergebnis.
