# zero-copy-spike-linux

Prototyp zum Spike `takt/spike-zero-copy-linux-vulkan-import`: Kann das wgpu, das der Workspace benutzt (27.0.1,
wgpu-hal 27.0.4), unter Linux auf dem Vulkan-Backend ein von VA-API dekodiertes Bild ohne Umweg über den
Systemspeicher lesen? Das Linux-Gegenstück zu [`tools/zero-copy-spike`](../zero-copy-spike/README.md); Ergebnis und
Messwerte stehen in `docs/reviews/phase-1.md`. Der Code ist Wegwerf-Code eines Spikes, kein Teil von Takt: eigener
Workspace, nur Linux, nicht in der CI.

Ein eigener Ordner neben dem Windows-Spike statt eines Schalters darin: dessen `Cargo.toml`, `build.rs` und
`interop.rs` hängen an D3D12 und der `windows`-Crate, und wer hier arbeitet, kann ihn nicht bauen. So bleibt er
unverändert. Gemeinsam ist nur der Shader (`../zero-copy-spike/src/nv12.wgsl`).

## Was er tut

FFmpeg (dynamisch gelinkt) demuxt und dekodiert mit VA-API, der Shader rechnet NV12 nach RGB in ein Ziel in
Bildgröße. Es geht kein Fenster auf.

| Schalter | Weg | Kopien je Bild |
|---|---|---|
| `--mode zero-copy` | `av_hwframe_map` nach `AV_PIX_FMT_DRM_PRIME`, die DMA-BUFs werden mit `ash` auf dem Gerät von wgpu zu einem `VkImage` mit DRM-Modifier, das `vulkan::Device::texture_from_raw` und `Device::create_texture_from_hal` einhüllen | keine |
| `--mode cpu` | `av_hwframe_transfer_data` (hwdownload) und `Queue::write_texture` | im Systemspeicher |
| `--mode decode` | nur dekodieren und darauf warten, die Untergrenze | keine |

Schalter für `zero-copy`:

- `--layout planes` (Vorgabe) legt je Ebene ein Bild an (`R8Unorm`, `Rg8Unorm`), `nv12` ein einziges im Format `NV12`
  wie unter Windows. Liegen die Ebenen in zwei Objekten, braucht `nv12` ein Bild mit `DISJOINT`, das ANV für
  DRM-Modifier nicht anbietet; `planes` geht immer. `--split-objects` spielt diesen Fall nach (dasselbe Objekt unter
  zwei Deskriptoren).
- `--acquire foreign` (Vorgabe): Jede Oberfläche des Decoders wird importiert und von wgpu aus
  `VK_IMAGE_LAYOUT_UNDEFINED` geholt, **bevor** der Decoder etwas hineinschreibt. Danach holen eigene Barrieren sie je
  Bild von `VK_QUEUE_FAMILY_FOREIGN_EXT` und geben sie zurück. `--acquire wgpu` lässt wgpu allein machen: der Übergang
  aus `UNDEFINED` trifft ein Bild, das schon da ist, und danach kommt keine Barriere mehr.
- `--wait sync-file` (Vorgabe) wartet auf der GPU auf den Zaun, den der Kernel am DMA-BUF führt
  (`DMA_BUF_IOCTL_EXPORT_SYNC_FILE`, als Semaphor importiert); `va` wartet mit `vaSyncSurface` auf der CPU; `none`
  wartet nicht und liefert falsche Bilder.
- `--in-flight N`: so viele Bilder dürfen zugleich auf der GPU sein. Der Decoder bekommt eine Oberfläche erst zurück,
  wenn die GPU sie gelesen hat.

`--verify DATEI` liest das Ziel nach jedem Bild zurück und schreibt je Bild eine Prüfsumme; `--fps 60` taktet auf
Echtzeit; `--validate` schaltet den Khronos-Validation-Layer mit Synchronisationsprüfung ein, und jede Meldung macht den
Lauf zum Fehler; `--probe` zeigt, was der Adapter für den Import anbietet.

Nur 8 bit (NV12). Ein Formatwechsel im Strom ist ein Fehler.

## Bauen und Messen

```sh
export TAKT_FFMPEG_DIR="$HOME/deps/ffmpeg-n9.0-linux64-lgpl-shared-9.0"   # include/, lib/, bin/
cargo build --release
compat/build.sh                                                          # siehe unten
export LD_LIBRARY_PATH="$PWD/target/compat:$TAKT_FFMPEG_DIR/lib"
target/release/zero-copy-spike-linux clip.mkv --verify zero-copy.txt
target/release/zero-copy-spike-linux clip.mkv --mode cpu --verify cpu.txt
cmp zero-copy.txt cpu.txt
VK_DRIVER_FILES="$PWD/target/compat/icd.json" target/release/zero-copy-spike-linux clip.mkv --validate
python3 measure.py --out result.csv h264-4k60.mkv hevc-4k60.mkv
```

`measure.py` misst von außen die CPU-Zeit des Prozesses, verschränkt die Durchgänge und schreibt mit, was der Rest der
Maschine währenddessen rechnet. `render_ms` und `video_ms` sind die Zeit der GPU-Einheiten aus
`/proc/self/fdinfo` (i915).

Testclips (das Rauschen gibt dem Decoder Arbeit):

```sh
ffmpeg -f lavfi -i "testsrc2=size=1920x1080:rate=60,noise=alls=8:allf=t" -t 30 \
  -c:v libx264 -preset veryfast -bf 3 -b:v 16M -g 120 -pix_fmt yuv420p h264-1080p60.mkv
ffmpeg -f lavfi -i "testsrc2=size=1920x1080:rate=60,noise=alls=8:allf=t" -t 30 \
  -c:v libx265 -preset ultrafast -b:v 10M -x265-params keyint=120 -pix_fmt yuv420p hevc-1080p60.mkv
```

## Alte Systembibliotheken

`compat/build.sh` baut zwei Stellvertreter nach `target/compat`, ohne etwas zu installieren:

- **`libva.so.2`**: FFmpeg 9 ruft in `av_hwframe_transfer_data` `vaMapBuffer2`, das es erst ab libva 2.21 gibt, und
  bricht sonst ab. Der Stellvertreter ergänzt nur diese Funktion. Nur `--mode cpu` braucht ihn.
- **`icd.json`**: Der Validation-Layer 1.3.275 fragt den Treiber nach einem Bild mit DRM-Modifier, ohne den Modifier zu
  nennen, und ANV stürzt darüber ab. Der Stellvertreter ergänzt die fehlende Struktur (mit dem Modifier `Y_TILED`, den
  die Decoder-Oberflächen auf Skylake haben) und reicht sonst alles an den Treiber durch. Nur für `--validate` mit
  einem so alten Layer.
