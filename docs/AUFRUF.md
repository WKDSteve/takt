# takt aus einer anderen App öffnen

Der Vertrag für Programme, die „Öffnen in takt“ anbieten. Was hier steht, bleibt gleich oder bekommt einen neuen Namen.
takt hat kein eigenes Link-Schema (`takt://`): Sonst könnte jede Webseite den Player mit einem Pfad starten.

## Der Aufruf

```text
takt-player.exe --reuse-window --start=312.500 -- D:\Aufnahmen\film.mkv
```

| Argument | Bedeutung |
|---|---|
| `--start=<Zeit>` | wo die erste Datei beginnt, in einem Stück mit der Zeit; Formen in [KAPITEL.md](KAPITEL.md) |
| `--reuse-window` | nimmt das Fenster, das schon offen ist; ohne die Option öffnet jeder Aufruf ein eigenes |
| `--` | danach kommen nur noch Dateien, auch wenn ein Name mit `-` beginnt |
| Datei | absoluter Pfad einer Datei; mehrere sind eine Playlist |

- **Keine Shell.** Das Programm wird direkt gestartet, jedes Argument für sich, nie als eine Zeile für `cmd` oder
  PowerShell.
- **Die Zeit** schreibt eine App am besten als Sekunden mit genau drei Nachkommastellen, aus ganzen Millisekunden
  gerechnet (`312500` → `312.500`). Größter Wert: `359999.999`.
- **Ein älteres takt** überspringt Optionen, die es nicht kennt: Es spielt die Datei dann von vorn in einem eigenen Fenster.
- **Nicht warten.** Der Prozess lebt so lange wie sein Fenster. Mit `--reuse-window` endet er nach höchstens etwa drei
  Sekunden, wenn das offene Fenster die Datei nimmt. Sein Exit-Code sagt nichts darüber, ob der Film spielt; das sagt das
  Fenster.

## Ob takt da ist

takt installiert sich nach `%LOCALAPPDATA%\takt\bin`. Eine App sucht nur dort, nicht im `PATH` und nicht im
Arbeitsordner, und zählt takt nur dann als vorhanden, wenn beide Dateien da sind:

- `takt-player.exe`
- `libmpv-2.dll`: ohne sie spielt der Build keine Dateien. Das veröffentlichte Zip enthält sie nicht.

Fehlt eine davon, bietet die App das Öffnen nicht an oder sagt, was fehlt. Sie installiert nichts.

## Was die App prüft, bevor sie startet

Pfad und Zeit kommen oft von außen (eine Seite, ein Text, ein Handy). Geprüft wird in der App, die startet, nicht in der Seite:

1. Den Pfad bildet die App selbst aus dem, was sie kennt (die Id einer Aufnahme), oder sie löst ihn auf und prüft, dass er in
   ihrem Ordner liegt, auch über Links und `..`.
2. Abgelehnt werden: relative Pfade, Netzwerkpfade (`\\server\…`: schon das Nachsehen meldet den Rechner dort an),
   Datenströme (`a.mkv:b`), Steuerzeichen, Adressen (`http:`, `file:`) und alles, was keine vorhandene Videodatei ist.
   Das gilt auch für einen Netzwerkordner, den der Benutzer in der App selbst eingetragen hat (so auch `appkit_hub::takt`).
3. Die Zeit ist eine ganze Zahl von Millisekunden von 0 bis 359 999 999. Alles andere startet nichts.
4. Eine Fehlermeldung an die Seite nennt keinen Pfad.

## Was takt selbst prüft

Eine Zeit, die keine ist, oder eine hinter dem Ende: Der Film spielt von vorn, und die Leiste sagt warum. Eine Datei, die es
nicht gibt, nennt die Leiste ebenfalls. Texte aus Dateinamen und Kapiteln werden nur angezeigt.

## Das offene Fenster

`--reuse-window` gibt die Dateien dem laufenden takt. Sie ersetzen die Playlist wie beim Hineinziehen, der Film spielt auch dann
los, wenn der vorige angehalten war, und das Fenster kommt nach vorn. Ohne Datei kommt nur das Fenster nach vorn.

- **Ist kein Fenster offen** oder antwortet es drei Sekunden lang nicht, öffnet der Aufruf ein eigenes. Der Film spielt
  nie doppelt.
- **Mehrere Fenster:** Es antwortet das, das zuerst offen war. Ein Messlauf (`--seconds`) nimmt nichts an.
- **Minimiert:** Unter Windows kommt das Fenster zurück. Unter Linux und macOS öffnet der Aufruf ein eigenes.
- **Der Weg** ist ein Ordner, in den nur der Benutzer schreiben kann (`%TEMP%\takt-player-window`, sonst `takt-player-window` in
  `$XDG_RUNTIME_DIR` bzw. `$TMPDIR`), kein Netz und kein Port. Sein Inhalt gehört takt und ist nicht Teil dieses Vertrags:
  Andere Programme rufen `takt-player` auf und schreiben dort nichts hinein.
