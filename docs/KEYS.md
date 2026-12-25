# Tasten von takt-player

Erzeugt aus `BINDINGS` in `apps/takt-player/src/app.rs`; der Test `docs_keys_md_is_the_table` hält die Datei daran fest (neu schreiben: `TAKT_WRITE_KEYS=1 cargo test -p takt-player docs_keys_md`). Das Hilfe-Overlay (`?`) zeigt dieselbe Tabelle.

Hat die Zahl neben dem Regler der Lautstärke den Fokus, gehören ihr alle Zeichen, die Leertaste, `Left`, `Right` und `Home`; Kommandos sind dort nur `Escape` und die F-Tasten.

| Taste | Wirkung |
|---|---|
| `Space` | play / pause |
| `Left` | jump back 5 s |
| `Right` | jump forward 5 s |
| `Home` | jump to the start |
| `PageUp` | to the start of the chapter, then to the one before |
| `PageDown` | to the next chapter |
| `9` | quieter (5 %) |
| `0` | louder (5 %) |
| `m` | mute / unmute |
| `j` | next subtitle track of the file (then none) |
| `#` | next sound track of the file |
| `z` | subtitles 100 ms earlier |
| `x` | subtitles 100 ms later |
| `i` | a part that is kept starts here |
| `o` | the part ends here |
| `e` | show / hide the parts and the export |
| `>` | next entry of the playlist |
| `<` | entry before in the playlist |
| `F8` | show / hide the playlist |
| `?` | show / hide this list of keys |
| `F3` | show / hide the diagnostics |
| `F4` | save the diagnostics (clipboard and a file) |
| `F6` | switch between libmpv and the own pipeline (no subtitles yet) |
| `Escape` | quit |

| Maus | Wirkung |
|---|---|
| Click / drag on the timeline | jump there |
| Drop files or folders | play them (a folder: its media files by name) |
| Drop with Shift held | append them to the playlist |
| Drop a subtitle file (.srt, .ass, .ssa, .vtt) | show it with the file that plays |
