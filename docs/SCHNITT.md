# Schnitt und Export im Player

`takt-player` schneidet eine Aufnahme zurecht, ohne das Bild neu zu kodieren: Teile markieren, die bleiben sollen, eine
Tonspur wählen, exportieren. Vorspann, Werbung und Nachlauf fallen heraus, das Bild bleibt Bit für Bit, was es war.

## Table of content

  - [Bedienung](#bedienung)
  - [Wohin ein Schnitt rutscht](#wohin-ein-schnitt-rutscht)
  - [Der Ton](#der-ton)
  - [Die Datei](#die-datei)
  - [ffmpeg](#ffmpeg)
  - [Grenzen](#grenzen)

---

## Bedienung

| Taste | Wirkung |
|---|---|
| `i` | ein Teil, der bleibt, beginnt hier |
| `o` | der Teil endet hier; ohne `i` davor beginnt er am Ende des vorigen Teils oder am Anfang der Datei |
| `e` | das Fenster „Cut“: Teile, Tonspur, Lautheit, Export |

„Hier“ ist die Position der Wiedergabe, und solange die Zeitleiste gezogen wird, die Stelle, an die sie gezogen ist.
Beliebig viele Teile (höchstens 50) gehen in einen Export, in der Reihenfolge der Datei; Teile, die sich berühren oder
überlappen, werden einer. Unter der Zeitleiste steht je Teil ein Balken, so wie er geschnitten wird. Im Fenster führt
ein Klick auf eine Zeit dorthin, `x` nimmt den Teil fort. Die Marken gehören zur Datei: spielt eine andere, sind sie weg.
Ein laufender Export geht dabei weiter; wird der Player geschlossen, bricht er ab.

## Wohin ein Schnitt rutscht

Ein Bild, das nur kopiert wird, lässt sich erst ab einem Keyframe dekodieren. Ein Teil beginnt darum am Keyframe an
oder vor seiner Marke und endet am ersten Keyframe an oder nach ihr (oder am Ende der Datei). Von dem Markierten geht
nichts verloren; mit kommt höchstens der Abstand zweier Keyframes, je nach Datei Bruchteile einer Sekunde bis zehn
Sekunden. Das Fenster nennt die Zeiten je Teil. Dafür liest `ffprobe` nach der ersten Marke die Datei einmal ganz.

Ein framegenauer Schnitt müsste die Ränder neu kodieren und kommt mit dem Encoder.

## Der Ton

- **Spur**: die, die gerade läuft, eine andere der Datei oder keine.
- **Ein Teil, keine Angleichung**: der Ton wird kopiert.
- **Mehrere Teile oder Angleichung**: der Ton wird dekodiert, auf das Sample genau geschnitten und als AAC neu kodiert
  (96 kbit/s je Kanal). Fehlt am Rand eines Teils Ton, steht dort Stille, damit er an der Naht beim Bild bleibt.
- **Lautheit** (EBU R 128): die Lautheit der Teile zusammen wird gemessen und mit einer festen Verstärkung auf −23 LUFS
  gebracht, höchstens so weit, dass die Spitze unter −1 dBTP bleibt. Die Dynamik ändert sich nicht.

## Die Datei

Der Export liegt neben der Quelle: `film (cut).mkv`, dann `film (cut 2).mkv`. Vorhandene Dateien werden nie
überschrieben. MP4 bleibt MP4, MOV bleibt MOV, Matroska und WebM werden Matroska. Bis er fertig ist, heißt er
`takt-cut-…`; erst die vollständige Datei bekommt ihren Namen. Bricht der Export ab oder scheitert er, verschwinden die
Arbeitsdateien. Mit mehreren Teilen braucht er vorübergehend den Platz des Ergebnisses ein zweites Mal.

## ffmpeg

Der Player bringt `ffmpeg` und `ffprobe` nicht mit und linkt sie nicht: er startet die Programme, die im `PATH` stehen,
oder die im Ordner aus `TAKT_FFMPEG_BIN`. Jeder Build ab 5.1 mit AAC-Encoder genügt, auch ein LGPL-Build. Sie laufen als
Kindprozess ohne Shell, mit leerer Umgebung bis auf eine feste Liste, begrenzter Ausgabe und ohne Fenster; kommt einer
zwei Minuten lang nicht voran, wird er beendet. Er darf nur Dateien öffnen (kein Netz) und nur Matroska und die
MP4-Familie lesen, also dieselben Container wie der eigene Demuxer.

## Grenzen

- Der Export enthält das Bild und eine Tonspur; Untertitel, Kapitel und Anhänge kommen nicht mit.
- In Dateien mit offenen Bildgruppen (oft HEVC) fehlen am Ende eines Teils bis zu ein paar Bilder: sie bräuchten den
  Keyframe dahinter. Gezeigt wird kein kaputtes Bild, das letzte steht so lange.
- Reine Tondateien und Bilder lassen sich nicht schneiden.
