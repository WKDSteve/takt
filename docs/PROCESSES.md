# Programs takt starts

**`takt-player` with libmpv: none to play a file.** It plays through libmpv inside its own process
(`apps/takt-player/src/mpv`) and draws with the GPU in its own window. Checked against a measurement
with `app-proc-watch`.

**Cut and export: `ffprobe` and `ffmpeg`, one at a time, only after `i` or `o`.** See
[below](#ffmpeg-and-ffprobe-for-the-cut). Whoever marks no part never starts them.

**`takt-player` with the own pipeline: two per file, three with a sound track.** When files play through
the own pipeline (`F6` in the window, or `TAKT_PIPELINE=own` at start; the default is libmpv), the player
starts `takt-demux-helper` and `takt-decode-helper` for the file that plays, and
`takt-audio-decode-helper` for the sound track that plays, through the one place
described below, and ends them with the file. It looks for them next to `takt-player`
(`TAKT_HELPER_DIR` names another directory). **Any other process started by the player is a bug.**

The release build is a window program (GUI subsystem): a double click and the Start menu link
open no console window. Started from a terminal it attaches to the terminal's console
(`AttachConsole`), so its output and errors appear there; the shell does not wait for it.

## ffmpeg and ffprobe for the cut

The parts of a file marked with `i` and `o` are cut and exported by the user's own `ffmpeg`
([SCHNITT.md](SCHNITT.md), German). Takt neither ships nor links these two programs. One place starts
them: `apps/takt-player/src/cut/proc.rs`.

| Program | When | What it does |
|---|---|---|
| `ffprobe` | twice, after the first mark of a file | Reads the streams, then the times of all pictures: where the file can be cut. |
| `ffmpeg` | **Export** in the window "Cut" | Copies each part of the picture into a work file, measures the loudness if that was asked for, and writes the export. One run after the other. |

| Rule | How |
|---|---|
| Which program | A closed list of two names, found in `PATH` or in the directory `TAKT_FFMPEG_BIN` names. No shell; every argument is passed on its own. |
| Environment | Empty but for a fixed list (`PATH`, the directories of the system, of the user and for temporary files). |
| What it may open | Local files (`-protocol_whitelist file`) of the Matroska and MP4 families; the list of the work files comes through stdin. No network, and a file cannot name another one. |
| Limits | 64 MiB on stdout, the last 64 KiB of stderr. A child that reports no progress for 120 s is ended. There is no limit on the whole run: a film takes as long as the disk needs. |
| An end on every path | Cancel, another file (while the keyframes are read) and closing the window end and reap the child, and the work files go. If the player itself is killed, a run of `ffmpeg` goes on to its end and its work file `takt-cut-…` stays beside the source. |

No console window opens for them (`CREATE_NO_WINDOW`).

## Helper processes of the own pipeline

From phase 1 on Takt puts what it does not trust or may not link behind a process boundary. One
place in the code starts such a process: `takt_ipc::process::HelperCommand` (`crates/takt-ipc`).
Everything it starts lives under the same rules (RS-04 and ENG-03 of the native rule set, applied
to a process that lives as long as its work):

| Rule | How |
|---|---|
| A watchdog | The helper raises a counter in the shared memory while it works and while it waits. A thread of the parent ends a helper whose counter stands still for 5 s; waiting for an answer has its own deadline, and missing it ends the helper too. |
| Byte limits | A frame on the control pipe above its limit, a record in the ring above its limit, more than 1 MiB on stderr or more than 1024 frames nobody fetched end the helper. Its memory is bounded under Windows (job object) and Linux (`RLIMIT_AS`); macOS has no such limit. |
| An end on every path | Dropping the handle ends and reaps the process. A helper whose parent dies sees its stdin close and exits at once (a thread does nothing but watch for it, so this holds for a helper that hangs too); under Windows a job object ends it as well. Under Windows a helper cannot start processes of its own. |
| No name to open | Data travels through anonymous shared memory with a wait-free ring, control through the helper's stdin and stdout with a versioned protocol; files reach a helper as inherited handles. Nothing has a name in any namespace. Under Unix a helper inherits these and nothing else: the child marks every descriptor from 3 on close-on-exec before it becomes the helper and unmarks the named ones (a C library in the parent does not always open with the flag). Under Windows the helper is started with the list of its handles (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`): its pipes, the ring and the named files, and no other handle, however inheritable another part of the program left it. The standard library has no such start on stable Rust, so `takt-ipc` calls `CreateProcessW` itself there. A handle on the list is inheritable for the moment of the start, and a process the program starts another way in that moment (without a list) would get it; helpers are started one at a time. |
| No trust | The parent checks every length, counter, offset and timestamp a helper sends, as it would bytes from a file, and ends a helper that sends something impossible. |

No console window opens for a helper (`CREATE_NO_WINDOW`).

| Program | Started by | What it does | Limits beyond the defaults |
|---|---|---|---|
| `takt-demux-helper` | `takt_demux::Demuxer`, one per open file | Parses one container file with libavformat (FFmpeg 9.0, LGPL, dynamically linked) and writes its packets into the ring. It gets the open file as a handle and no path, may use a fixed list of demuxers (Matroska, WebM, the MP4 family) and opens nothing else. | 2 GiB of memory, packets up to 8 MiB, a ring of 16 MiB, 30 s to open a file, 512 MiB of reads without a packet |
| `takt-decode-helper` | `takt_decode::Decoder`, one per video stream that is decoded in software | Decodes H.264, HEVC and VP9 with libavcodec and AV1 with dav1d (libavcodec's decoder `libdav1d`; FFmpeg 9.0, LGPL, dynamically linked) and writes the pictures into the ring. It gets no file and no handle but its pipes and the ring: the compressed packets come from the parent over the control pipe, at most a fixed number at a time. It decodes the codecs of a fixed list and nothing else. | 3 GiB of memory, packets up to 8 MiB, a ring for three pictures of the stream's size (16 MiB to 1 GiB), 10 s to open the decoder |
| `takt-audio-decode-helper` | `takt_decode::AudioDecoder`, one per audio stream that is decoded (the player starts it for the track that plays) | Decodes AAC, Opus, AC-3, FLAC and six kinds of PCM with libavcodec's own decoders (FFmpeg 9.0, LGPL, dynamically linked) and writes the sound into the ring as interleaved 32-bit float, in records of at most 16 384 frames. Like the decode helper it gets no file and no handle but its pipes and the ring, takes its packets over the control pipe within a window and decodes the codecs of a fixed list and nothing else. What the container wants thrown away (the lead-in of a codec, the padding at the end) goes with the packet and is cut by libavcodec. The parent checks every record before it uses it and bounds every sample (no NaN, nothing above eight times full scale). | 512 MiB of memory, packets up to 1 MiB, a ring of 4 MiB, 10 s to open the decoder |
| `takt-ai-null` | `takt_ai::AiService`, only with `takt-player --ai-null` (since 2026-12-25) | The AI service without a model: it answers a job for markers with one marker every ten seconds and does nothing else. It gets no file, no picture and no sound. The protocol of the AI services: `docs/AI-PROTOCOL.md`. | Confined; 1 GiB of memory; records up to 4 MiB in a ring of 8 MiB; a job ends the service after 10 minutes or 65 536 results |
| `takt-ai-probe` | the tests of `takt-ai` only | An AI service that hangs, dies, lies or floods on demand. Not part of any product. | set by each test |
| `takt-ipc-probe` | the tests of `takt-ipc` only | A helper that hangs, floods, lies or dies on demand. Not part of any product. | set by each test |

### What a packet carries besides its data

A container can say something about a single packet: libavcodec calls it side data and has some
forty types of it. `takt-demux-helper` passes on the types a part of Takt uses, or an open task
needs, and throws the others away; the parent knows no way to receive them.

| Side data of libavcodec | | Why |
|---|---|---|
| `NEW_EXTRADATA` | passed on | The codec configuration changes in the middle of the file (an MP4 track with several sample descriptions). `takt-decode` hands it to the decoder; without it the rest of such a file does not decode. |
| `SKIP_SAMPLES` | passed on | Samples to throw away after decoding: the delay of the encoder at the start, the padding at the end. The sound of the own pipeline needs it (`takt/eigene-pipeline-ton`). Its two "reason" bytes stay behind: nothing would read them. |
| `DYNAMIC_HDR10_PLUS` and other metadata of the picture | dropped | No tone mapping of Takt uses metadata that changes with the picture. The static values (mastering display, MaxCLL, MaxFALL) are no side data of a packet in the containers Takt opens: they belong to the stream and travel with its parameters, or stand in the bitstream, and `takt-decode-helper` reads them from every picture. |
| `MATROSKA_BLOCKADDITIONAL` | dropped | Mostly the alpha plane of VP9; the decoder takes no picture with alpha. |
| `PALETTE`, `PARAM_CHANGE`, `ENCRYPTION_INFO`, `WEBVTT_*` and the rest | dropped | For codecs Takt does not decode, for encrypted files it does not play, or for text it does not show yet. |

A record of the ring is the data, the side data and the tail; all numbers are little endian:

```text
record      data | side data | tail (48 bytes; at 40 the length of the side data, u32)
side data   entries, each: kind u32 | length u32 | bytes
  kind 1    new extradata: 1 byte to 1 MiB
  kind 2    skip samples: start u32 | end u32
```

Every kind occurs at most once, so a packet has at most two entries and 1 MiB and 24 bytes of them.
The parent copies the record out of the shared memory once and reads lengths and entries from that
copy. A packet without side data has the length 0 there, and nothing is allocated for it. A helper
that sends an unknown kind, one twice or a wrong length is ended.

libavformat announces a new configuration once, with the packet it starts at. If a seek throws that
packet away, or it is too large for a record, the rest of the stream would not decode; so the helper
keeps the last configuration of each stream that has changed and sends it again with the first packet
of the stream after a seek, or after a packet that was dropped.

**Confinement by the operating system** (`Limits::sandbox` of `takt-ipc`, on for all three helpers). A
helper that is asked confines itself in `connect`: after its ring is mapped and its file adopted, with the
libraries loaded and one thread running, before it reads a byte of the file or a packet. It then says
which layers hold, in a frame right behind its hello (`Confinement`); a helper program that does not say
it fails the start. `takt-player` writes one line to stderr per run when less holds than this build knows
how to ask for, so a missing layer is never missing silently.

| System | What holds | What does not |
|---|---|---|
| Linux | `no_new_privs`; Landlock without a rule (no path opens, is created, removed or executed; from ABI 4 no TCP socket, from ABI 6 no signal and no abstract Unix socket leaves the process); a seccomp filter that answers `EPERM` to opening by path, sockets, `execve`, `fork`, `ptrace`, `process_vm_*`, `io_uring`, `memfd_create`, signals to other processes and the calls that change the file system (`clone3` gets `ENOSYS`, `clone` only starts threads; a call in another architecture's numbering ends the process) | A kernel or container without Landlock or without seccomp leaves that layer out and the helper runs on, reporting it. The filter is a list of what is refused, not of what is allowed: FFmpeg, its threads and the C library use more calls than can be named with confidence. Architectures other than x86-64 and arm64 get no filter. |
| Windows | A restricted token: every privilege but the one to pass through directories is gone, the user and every group count for refusals only, and the one restricting identity is the null SID, to which nothing is granted. Nothing that is opened by a name opens: no file, no key of the registry, no named object, no program. Low integrity. A job that keeps the helper from the clipboard, the windows of other processes, the global atoms, the settings of the system and other desktops. The helper reports `restricted_token`, `low_integrity` and `job_ui`. For its start its first thread borrows a second token that opens what the player opens (the libraries of the program load with it); the helper gives it up where it confines itself, the parent keeps no handle to it, and a helper that cannot give it up does not go on. Under every helper, asked or not: created suspended, put under its job (memory limit, no process of its own, ended with the parent) and only then let run, with the list of the handles it inherits. | The network is not closed by a layer of its own (no AppContainer, no rule of a firewall): a socket fails because the socket library cannot start under this token (`WSAStartup` fails with 10107, measured), which is an effect of the token and not a promise of the system. What is open stays open: the handles on the list, and anything a library opened before the helper confined itself. An object whose owner gave it no access list at all opens for every token, this one too. The helper has no console. Without the tokens (`CreateRestrictedToken` fails) no helper is started. |
| macOS | The sandbox profile for pure computation, which the helper applies to itself (`sandbox_init`): no path opens, is created, changed or executed, no socket is made, no program is started. The helper reports `sandbox_profile`. Descriptors that are open stay usable. | No memory limit: the system refuses to set one (below). Apple marks `sandbox_init` as deprecated and still ships it; on a system where the call fails the helper runs on, reports an empty set and says why; the line of the player carries that text. No test tries whether a service of the system can still be looked up. |

Measured on WSL2 (kernel 6.18, x86-64): all three layers hold, and a probe that tries to read a file of
the user, create one, make a socket, start a program and reopen the file it holds through
`/proc/self/fd` fails at each (`a_confined_helper_reaches_no_file_no_socket_and_no_program`); with
Landlock taken out the seccomp filter alone still refuses all five.

Measured on Windows 11 (26300, x86-64): all three layers hold, and the same probe fails to read the file,
to create one, to make a socket, to start a program and to change the attributes of the file, while it
still reads the file it was handed (`a_confined_helper_still_reads_the_file_it_was_handed`). Taken out one
at a time: a helper that keeps the borrowed token reads, creates and makes a socket; without the
restricted token or without the limits of the job the report lacks that layer and the test fails.

A known limit of the borrowed token under Windows: only the first thread of a helper has it. A thread that
a library starts while it is loaded, before the helper confines itself, runs with the token of the process
from its first instruction, and what it opens by a name is refused: a file or a key of the registry with
"access denied" (error 5), a library with `0xC0000022`. A helper whose first thread has no borrowed token
at all ends before `main` with that code (measured); a late thread of a library was not measured, because
the three helpers have none: with FFmpeg 9.0 they load and play (`the_helpers_of_a_film_with_sound_are_confined`).
A new library in a helper that fails this way needs its work done on the first thread, or loaded before the
thread starts.

Measured on the hosted Mac (macOS 26.7.3, arm64; there is no Mac among the machines of this project): the
same probe fails to read the file, to create one, to make a socket, to start a program, to reopen the file it
holds through `/dev/fd` and to change the mode of the file, while a helper that was not asked does all of
it, and a confined one still reads the file it was handed. The App Sandbox proper needs signed
programs with entitlements, binds a program from its start and belongs to the packaging, not to `takt-ipc`.

A memory limit has no working call there: `setrlimit` refuses `RLIMIT_AS` and `RLIMIT_DATA` of 1 GiB with
`EINVAL`, and a process that asked for either takes 3 GiB afterwards. Processes of its own need no ban of
their own: the profile refuses them (`RLIMIT_NPROC` would count the processes of the user, not of the helper).

The tests of this layer run on private machines and in the hosted CI, not on a managed machine with
endpoint protection: a process created suspended with a restricted token, whose thread is given another
token from outside, is the shape such software watches for.

An install does not carry the helpers yet (`scripts/build-install.ps1`, the rolling zip): the own
pipeline plays from a checkout, where cargo puts the player and the helpers into one directory.

`takt-demux-helper --about`, `takt-decode-helper --about` and `takt-audio-decode-helper --about`
print the FFmpeg they run with (the decode helpers also which decoder they have for each codec). Started by hand without that argument a
helper says that it is started by Takt and exits with code 2.
