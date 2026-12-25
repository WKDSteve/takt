# Startzeit und Kapitel

## Ein Video an einer Stelle öffnen

```text
takt-player --start=312 film.mkv
takt-player --start=05:12.500 film.mkv
takt-player "film.mkv#t=312"
```

- Eine Zeit ist eine Zahl von Sekunden (`312`, `312.5`), `mm:ss` oder `hh:mm:ss`, höchstens 99:59:59.999. Weiter als
  bis zur Millisekunde wird nicht gelesen.
- `--start=` steht immer in einem Stück mit der Zeit. `--start 312` hielte `312` für eine Datei.
- `#t=` ist die Schreibweise der Media Fragments: auch `#t=npt:312` und `#t=312,340` gehen, das Ende wird nicht benutzt.
  Gibt es eine Datei, die wirklich so heißt, ist sie gemeint.
- Bei mehreren Dateien gilt die Startzeit für die erste. `--start=` geht `#t=` vor.
- Eine Zeit, die keine ist, oder eine hinter dem Ende: Der Film spielt von vorn, und die Leiste sagt warum.

Jeder Aufruf öffnet ein eigenes Fenster. Mit `--reuse-window` geht der Film an das Fenster, das schon offen ist
([AUFRUF.md](AUFRUF.md), auch für Programme, die takt starten).

## Kapitel

Liegt neben `film.mkv` eine Datei `film.chapters.vtt`, zeigt der Player ihre Kapitel: das Menü „Chapters“ in der Leiste,
Striche auf der Zeitleiste, `PageUp` und `PageDown` für das Kapitel davor und das nächste.

```text
WEBVTT

00:00:00.000 --> 00:05:12.000
Einleitung

00:05:12.000 --> 99:59:59.999
Hauptteil
```

- Das Ende 99:59:59.999 heißt „bis zum Schluss“.
- Gelesen werden höchstens 500 Kapitel und Titel bis 300 Zeichen. Was kein Kapitel ist, fällt weg, und die Leiste nennt
  die erste solche Zeile. Kapitel hinter dem Ende des Films werden nicht gezeigt.
- Nicht gelesen werden eine Datei über 1 MiB, eine ohne `WEBVTT` am Anfang und ein Link.
- Kapitel, die im Video selbst stehen (Matroska, MP4), zeigt der Player noch nicht. Er ändert die Datei nie.
