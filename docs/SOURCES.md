# Quellen-API (Entwurf)

Stand: Die Typen gibt es (`takt-core`, Modul `source`), Dateien laufen über sie. Eine Live-Quelle öffnet noch kein Backend: Sie
wird mit `Unsupported` abgelehnt. Das folgt nach Gate 0 (`takt/quellen-api-externe-quellen`).

Hintergrund der Entscheidung: `takt/ROADMAP/reports/2026-10-31_streamtap-integration.md` im Vault.

## Grundsätze

1. **Daten in Standardformaten, Steuerung im eigenen Protokoll.** Medien sind fragmentiertes MP4/CMAF oder Matroska.
   Das Protokoll trägt nur, was kein Container kennt: Sitzung, Lücken, Qualitätswechsel, DRM-Kennzeichen, Fortschritt.
2. **Versioniert, mit Fähigkeiten-Handshake.** takt fragt, was die Quelle kann, und nimmt nichts an.
3. **Nur lokal, nur mit Kopplung.** Named Pipe oder Unix-Socket, Token aus dem Pairing, nie in einer URL (dort landet
   es in Logs und Prozesslisten).
4. **Fremde Eingabe bleibt fremd.** Alles, was über die Schnittstelle kommt, wird geprüft und in einem
   Sandbox-Prozess demuxt, egal wer liefert.

## Ein Rahmen, kein zweiter

Das Provider-Protokoll nutzt denselben Rahmen wie die KI-Hilfsprozesse (`takt/ki-schnittstelle-zone-3-protokoll`,
`docs/AI-PROTOCOL.md`, sobald es sie gibt) und das beschlossene IPC: Pipe mit versioniertem Protokoll für die Steuerung,
Nachrichten mit Länge vorweg, Shared Memory für große Daten. Beide unterscheiden sich nur in den Nachrichten. Wer den
Rahmen zuerst baut, baut ihn für beide.

## Quelltypen

| Typ | Was es ist | Beispiel |
|---|---|---|
| `File` | eine lokale Datei | `D:\mitschnitt.mkv` |
| `Live` | ein Strom, den ein anderes Programm auf diesem Rechner ausgibt, während er wächst: Adresse und Token | `http://127.0.0.1:8123/session/42.mp4` |
| `Named` | ein Name, den das Backend selbst kennt; nur für Messläufe und Tests | `null://motion` |

Eine entfernte URL ist keine Quelle. `LoopbackUrl` nimmt nur `http://127.0.0.1` und `http://[::1]`, beide mit Port, und
kein `localhost`: Den Namen kann das System auf einen anderen Rechner auflösen. Das Token (`BearerToken`) steht nie in der
Adresse und erscheint weder in `Debug` noch in einem Fehlertext.

`MediaInfo` sagt mit `growing`, ob die Quelle noch länger wird, und mit `seekable_range`, wohin gesprungen werden kann, wenn das
weniger ist als die ganze Quelle. `Marker` beschreibt, was ein Lieferant über eine Stelle sagt: Lücke, Kapitel, Qualitätswechsel.

## Provider-Protokoll

> Überholt: takt nimmt als Protokoll des ersten Lieferanten die Capture-API von streamtap und baut keine zweite Fassade
> (entschieden am 2026-12-25). Der Abschnitt wird mit dem Abnehmer der Capture-API ersetzt und ist bis dahin nur der alte Entwurf.

Jede Nachricht ist JSON in einem Rahmen mit Länge vorweg. Unbekannte Felder werden ignoriert, eine unbekannte Nachricht
beantwortet die Gegenseite mit `error` und läuft weiter.

**Handshake.** takt beginnt; die Versionen sind ganze Zahlen, und es gilt die höchste, die beide kennen.

```json
{"type":"hello","versions":[1],"token":"<aus dem Pairing>"}
{"type":"hello","version":1,"name":"streamtap","capabilities":["live","timeshift","gaps","tracks"]}
```

Fehlt eine Fähigkeit, nutzt takt sie nicht:

| Fähigkeit | Bedeutung |
|---|---|
| `live` | die Quelle wächst, während sie gespielt wird |
| `timeshift` | Springen innerhalb des Puffers geht (`seekable_range`) |
| `gaps` | die Quelle meldet Lücken als `marker` |
| `tracks` | die Quelle meldet Spuren einzeln |

**Sitzungen und Daten.**

```json
{"type":"list_sessions"}
{"type":"sessions","sessions":[{"id":"42","title":"Tab 3","codecs":["avc1","mp4a"],"drm":false}]}
{"type":"open","session":"42"}
{"type":"opened","session":"42","uri":"http://127.0.0.1:8123/session/42.mp4","growing":true}
```

**Ereignisse** kommen ohne Anfrage:

```json
{"type":"progress","session":"42","duration_us":183000000,"seekable_from_us":120000000}
{"type":"marker","session":"42","marker":{"kind":"gap","at_us":90000000,"length_us":1500000}}
{"type":"end","session":"42","reason":"stopped"}
```

**Fehler.** `{"type":"error","code":"drm","message":"..."}`. Die Codes sind Teil des Protokolls, der Text ist nur für
Menschen.

## Wachsende Quellen im Player

- Die `AudioMasterClock` bleibt die eine Uhr (`docs/THREADS-UND-UHREN.md`, Invariante 3). Eine wachsende Quelle ändert
  nichts an der Uhr, nur an der Dauer.
- Die Dauer wird aus `progress` nachgeführt. Die Zeitleiste zeigt sie als wachsend.
- Am wachsenden Ende wartet der Player: Er pausiert die Uhr und meldet „wartet auf Daten“, statt EOF zu melden. Erst ein
  `end` der Quelle ist das Ende.
- Eine Lücke wird als `Marker::Gap` gezeigt. Die Uhr läuft nicht über eine Lücke hinweg, ohne dass die Zeitleiste sie
  zeigt.
- Ein Sprung außerhalb von `seekable_range` wird auf die Grenze gelegt und im Overlay gemeldet.

## DRM

Eine Quelle mit DRM-Kennzeichen (`"drm": true`) wird abgelehnt, mit einem Satz, warum. takt versucht nie, sie zu
öffnen und umgeht keinen Schutz (KONZEPT, Nicht-Ziele).

## Offen bis zur Umsetzung

- Beispielclient und Konformitätstests im Testkit, damit ein dritter Lieferant ohne den Code von takt gebaut werden
  kann.
- Ob Provider Daten auch über Shared Memory statt über eine Loopback-URL geben.
