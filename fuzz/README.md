# Fuzzing

Drei Ziele. `protocol_reader` ist die Leseseite des Hilfsprozess-Protokolls (`takt-ipc` und `takt-demux`). Der Hauptprozess liest dort Bytes eines Prozesses, der fremde Dateien parst; das Ziel füttert genau diese Leseseite mit beliebigen Bytes: die Frames der Steuer-Pipe und ihre Nachrichten, die Zähler und Records des Rings (am Stück und in Teilen gelesen, auch während der Schreiber sie ändert), die Stream-Tabelle und die Pakete. Der Harness selbst ist `takt_demux::fuzzing::read_untrusted` und läuft mit festen Eingaben auch in den normalen Tests (`cargo test -p takt-demux fuzzing`).

`decode_reader` ist die Leseseite des Decoders (`takt-decode`): der Kopf eines Frame-Records (Format, Größe, Zeilenlängen gegen die Länge der Ebenen), die Kopie der Ebenen in ein Frame des Pools (planar, NV12, P010; auch aus einem echten Ring, verglichen mit denselben Bytes am Stück), die Zähler des Paket-Fensters, Folgen von Records in einen Decoder mit vollem und leerem Pool, und was der Hilfsprozess von seinem Elternprozess liest (Konfiguration, Paket, Flush). Seit 2026-12-24 dazu die Leseseite des Ton-Decoders (`audio_proto`, `audio_intake`): der Schwanz eines Ton-Records (Frames, Rate, Kanäle gegen die Länge der Samples), die Kopie der Samples in einen Block (auch aus einem echten Ring), der Schnitt vor dem Ziel eines Sprungs, und Konfiguration und Paket des Ton-Hilfsprozesses. Der Harness ist `takt_decode::fuzzing::read_untrusted` und läuft ebenfalls in den normalen Tests (`cargo test -p takt-decode fuzzing`). Er liegt in `takt-decode` und nicht in `takt_demux::fuzzing`, weil `takt-decode` von `takt-demux` abhängt und nicht umgekehrt.

`ai_reader` ist die Leseseite des Protokolls der KI-Dienste (`takt-ai`, `docs/AI-PROTOCOL.md`): die Rahmen der Pipe mit Beschreibung, Auftrag, Fortschritt und Fehler, und die Records der Ergebnisse (Untertitel, Marker, Szenenwechsel, Transkript, Bildmaske, Ende eines Auftrags). Geprüft wird außer „kein Panic“, dass nichts über die Grenzen der Typen hinaus herauskommt (Textlänge, keine Steuerzeichen, Maske so groß wie ihre Seiten) und dass alles Angenommene ein zweites Senden übersteht. Der Harness liegt in `takt_ai::fuzzing`; die normalen Tests lassen ihn über die Startwerte, über jeden abgeschnittenen und beschädigten Startwert und über 20 000 zufällig veränderte laufen, auch dort, wo es keinen Fuzzer gibt.

Braucht eine Nightly-Toolchain und `cargo-fuzz`; libFuzzer trägt unter Linux und macOS, unter Windows über WSL:

```bash
rustup toolchain install nightly
cargo install cargo-fuzz
# Startkorpus: gültige Eingaben je Nachricht, aus den echten Encodern.
TAKT_FUZZ_SEEDS="$PWD/fuzz/corpus/protocol_reader" cargo test -p takt-demux fuzzing
# Eine Stunde, Eingaben bis 4096 Bytes.
cargo +nightly fuzz run protocol_reader -- -max_total_time=3600 -max_len=4096

# Dasselbe für den Decoder.
TAKT_FUZZ_SEEDS_DECODE="$PWD/fuzz/corpus/decode_reader" cargo test -p takt-decode fuzzing
cargo +nightly fuzz run decode_reader -- -max_total_time=3600 -max_len=4096

# Und für die KI-Dienste.
TAKT_FUZZ_SEEDS_AI="$PWD/fuzz/corpus/ai_reader" cargo test -p takt-ai fuzzing
cargo +nightly fuzz run ai_reader -- -max_total_time=3600 -max_len=4096
```

Ein Fund liegt danach unter `fuzz/artifacts/<Ziel>/`; `cargo +nightly fuzz run <Ziel> <Datei>` spielt ihn nach. Ergebnisse der Läufe stehen in `docs/reviews/phase-1.md`.

Dieses Verzeichnis ist ein eigener Cargo-Workspace und kein Teil eines Builds, Tests oder Release; `libfuzzer-sys` ist deshalb keine Abhängigkeit des Workspace. Die CI übersetzt die Ziele nur (Job `fuzz`, mit Stable), sie lässt keins laufen. Ein neues Ziel braucht seinen Eintrag `[[bin]]` in `Cargo.toml`, sonst ist der Job rot.
