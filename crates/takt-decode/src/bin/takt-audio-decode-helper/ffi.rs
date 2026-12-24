// SPDX-License-Identifier: GPL-3.0-or-later
//! libavcodec behind a safe type: [`Audio`] is one opened audio decoder.
//!
//! The one module of this program with `unsafe` (KONZEPT, unsafe policy), and it only exists in a
//! build with FFmpeg (`FFMPEG_DIR`, cfg `takt_ffmpeg`). It is the sibling of the module of the
//! same name in `takt-decode-helper` and follows its rules, which are written out there: no
//! generated bindings, the decoder context only through a pointer, and the structures that have
//! no accessors declared by their leading part and pinned three ways (the build refuses headers
//! of another major version, [`libraries_match`] refuses libraries of another one, and the
//! offsets are asserted at compile time against the numbers `layout/layout.c` prints for the real
//! headers; `scripts/check-layout-offsets.py` compares the two on the machine at hand).
//!
//! The two modules declare the same structures on purpose instead of sharing a file: each helper
//! is a program of its own, and what one of them reads of a structure is checked where it reads
//! it. The tests compare every decoded sample with what the `ffmpeg` program of the same FFmpeg
//! decodes from the same file.
#![allow(unsafe_code)]

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::marker::{PhantomData, PhantomPinned};
use std::mem::offset_of;
use std::ptr::{self, NonNull};

use takt_decode::audio_proto::{
    self, AudioConfig, MAX_CHANNELS, MAX_RATE, MIN_RATE, SampleKind, WireAudioPacket,
};
use takt_decode::proto::WirePacket;

/// The major versions this module is written for (FFmpeg 9.0).
const AVCODEC_MAJOR: c_uint = 63;
const AVUTIL_MAJOR: c_uint = 61;

const AV_NOPTS_VALUE: i64 = i64::MIN;
const AVERROR_EOF: c_int = -541_478_725;
/// `AVERROR(EAGAIN)`: `EAGAIN` is 11 for the C libraries of Windows and Linux, 35 for macOS.
#[cfg(not(target_os = "macos"))]
const AVERROR_EAGAIN: c_int = -11;
#[cfg(target_os = "macos")]
const AVERROR_EAGAIN: c_int = -35;
const AVERROR_EINVAL: c_int = -22;
const AV_LOG_QUIET: c_int = -8;
const AVMEDIA_TYPE_AUDIO: c_int = 1;
const AV_PKT_DATA_NEW_EXTRADATA: c_int = 1;
const AV_PKT_DATA_SKIP_SAMPLES: c_int = 11;
/// Bytes of the side data `AV_PKT_DATA_SKIP_SAMPLES`: two `u32` and two reasons.
const SKIP_SAMPLES_SIZE: usize = 10;
const AV_PKT_FLAG_KEY: c_int = 1;
const AV_PKT_FLAG_CORRUPT: c_int = 2;
const AV_PKT_FLAG_DISCARD: c_int = 4;
const AV_FRAME_FLAG_CORRUPT: c_int = 1;
const AV_CHANNEL_ORDER_NATIVE: c_int = 1;
const AV_SAMPLE_FMT_S16: c_int = 1;
const AV_SAMPLE_FMT_S32: c_int = 2;
const AV_SAMPLE_FMT_FLT: c_int = 3;
const AV_SAMPLE_FMT_S16P: c_int = 6;
const AV_SAMPLE_FMT_S32P: c_int = 7;
const AV_SAMPLE_FMT_FLTP: c_int = 8;
/// Bytes of zeros libavcodec wants behind every buffer of compressed data.
const AV_INPUT_BUFFER_PADDING_SIZE: usize = 64;
/// Pointers in `AVFrame::data`: a planar block of up to that many channels has all its planes
/// there.
const AV_NUM_DATA_POINTERS: usize = 8;

/// A structure of the library that is only handled through pointers. The marker keeps it from
/// being `Send`, `Sync` or `Unpin` by accident (Nomicon pattern).
#[repr(C)]
struct Opaque {
    _private: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

/// `AVRational`.
#[repr(C)]
#[derive(Clone, Copy)]
struct AVRational {
    num: c_int,
    den: c_int,
}

/// `AVChannelLayout` (libavutil 61).
#[repr(C)]
struct AVChannelLayout {
    order: c_int,
    nb_channels: c_int,
    /// The union `u`: the mask of the native order, or a pointer to a custom map.
    mask: u64,
    opaque: *mut c_void,
}

/// The head of `AVCodec`: its name and what it codes.
#[repr(C)]
struct AVCodec {
    name: *const c_char,
    long_name: *const c_char,
    kind: c_int,
    id: c_int,
}

/// The head of `AVCodecParameters` (libavcodec 63), up to `block_align`.
#[repr(C)]
struct AVCodecParameters {
    codec_type: c_int,
    codec_id: c_int,
    codec_tag: u32,
    extradata: *mut u8,
    extradata_size: c_int,
    coded_side_data: *mut c_void,
    nb_coded_side_data: c_int,
    format: c_int,
    bit_rate: i64,
    bits_per_coded_sample: c_int,
    bits_per_raw_sample: c_int,
    profile: c_int,
    level: c_int,
    width: c_int,
    height: c_int,
    sample_aspect_ratio: AVRational,
    framerate: AVRational,
    field_order: c_int,
    color_range: c_int,
    color_primaries: c_int,
    color_trc: c_int,
    color_space: c_int,
    chroma_location: c_int,
    video_delay: c_int,
    ch_layout: AVChannelLayout,
    sample_rate: c_int,
    block_align: c_int,
}

/// The head of `AVPacket` (libavcodec 63), up to `duration`.
#[repr(C)]
struct AVPacket {
    buf: *mut c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: c_int,
    stream_index: c_int,
    flags: c_int,
    side_data: *mut c_void,
    side_data_elems: c_int,
    duration: i64,
}

/// The head of `AVFrame` (libavutil 61), up to `ch_layout`.
#[repr(C)]
struct AVFrame {
    data: [*mut u8; AV_NUM_DATA_POINTERS],
    linesize: [c_int; AV_NUM_DATA_POINTERS],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
    pict_type: c_int,
    sample_aspect_ratio: AVRational,
    pts: i64,
    pkt_dts: i64,
    time_base: AVRational,
    quality: c_int,
    opaque: *mut c_void,
    repeat_pict: c_int,
    sample_rate: c_int,
    buf: [*mut c_void; AV_NUM_DATA_POINTERS],
    extended_buf: *mut *mut c_void,
    nb_extended_buf: c_int,
    side_data: *mut *mut c_void,
    nb_side_data: c_int,
    flags: c_int,
    color_range: c_int,
    color_primaries: c_int,
    color_trc: c_int,
    colorspace: c_int,
    chroma_location: c_int,
    best_effort_timestamp: i64,
    metadata: *mut c_void,
    decode_error_flags: c_int,
    hw_frames_ctx: *mut c_void,
    opaque_ref: *mut c_void,
    crop_top: usize,
    crop_bottom: usize,
    crop_left: usize,
    crop_right: usize,
    private_ref: *mut c_void,
    ch_layout: AVChannelLayout,
}

// The offsets `layout/layout.c` printed for FFmpeg 9.0 (libavcodec 63, libavutil 61) on
// x86_64-pc-windows-msvc (clang, 2026-12-24). A structure above that drifts from the header fails
// the build here; `scripts/check-layout-offsets.py` compares the numbers with the headers on
// every other system the CI builds on.
#[cfg(all(target_pointer_width = "64", any(windows, unix)))]
const _: () = {
    assert!(offset_of!(AVCodec, name) == 0);
    assert!(offset_of!(AVCodec, kind) == 16);
    assert!(offset_of!(AVCodec, id) == 20);
    assert!(offset_of!(AVChannelLayout, order) == 0);
    assert!(offset_of!(AVChannelLayout, nb_channels) == 4);
    assert!(offset_of!(AVChannelLayout, mask) == 8);
    assert!(offset_of!(AVChannelLayout, opaque) == 16);
    assert!(offset_of!(AVCodecParameters, codec_id) == 4);
    assert!(offset_of!(AVCodecParameters, extradata) == 16);
    assert!(offset_of!(AVCodecParameters, extradata_size) == 24);
    assert!(offset_of!(AVCodecParameters, bits_per_coded_sample) == 56);
    assert!(offset_of!(AVCodecParameters, ch_layout) == 128);
    assert!(offset_of!(AVCodecParameters, sample_rate) == 152);
    assert!(offset_of!(AVCodecParameters, block_align) == 156);
    assert!(offset_of!(AVPacket, pts) == 8);
    assert!(offset_of!(AVPacket, dts) == 16);
    assert!(offset_of!(AVPacket, data) == 24);
    assert!(offset_of!(AVPacket, size) == 32);
    assert!(offset_of!(AVPacket, flags) == 40);
    assert!(offset_of!(AVPacket, duration) == 64);
    assert!(offset_of!(AVFrame, data) == 0);
    assert!(offset_of!(AVFrame, nb_samples) == 112);
    assert!(offset_of!(AVFrame, format) == 116);
    assert!(offset_of!(AVFrame, pts) == 136);
    assert!(offset_of!(AVFrame, sample_rate) == 180);
    assert!(offset_of!(AVFrame, flags) == 276);
    assert!(offset_of!(AVFrame, best_effort_timestamp) == 304);
    assert!(offset_of!(AVFrame, ch_layout) == 384);
};

#[link(name = "avcodec")]
unsafe extern "C" {
    /// `(major << 16) | (minor << 8) | micro` of the library that was loaded.
    safe fn avcodec_version() -> c_uint;
    /// A static, NUL-terminated text.
    safe fn avcodec_license() -> *const c_char;
    /// The static description of a decoder, or null when the library has none of that name.
    fn avcodec_find_decoder_by_name(name: *const c_char) -> *const AVCodec;
    fn avcodec_alloc_context3(codec: *const AVCodec) -> *mut Opaque;
    fn avcodec_free_context(avctx: *mut *mut Opaque);
    /// New parameters with every field at its "unknown", or null without memory.
    safe fn avcodec_parameters_alloc() -> *mut AVCodecParameters;
    fn avcodec_parameters_free(par: *mut *mut AVCodecParameters);
    fn avcodec_parameters_to_context(codec: *mut Opaque, par: *const AVCodecParameters) -> c_int;
    fn avcodec_open2(avctx: *mut Opaque, codec: *const AVCodec, options: *mut *mut Opaque)
    -> c_int;
    fn avcodec_send_packet(avctx: *mut Opaque, avpkt: *const AVPacket) -> c_int;
    fn avcodec_receive_frame(avctx: *mut Opaque, frame: *mut AVFrame) -> c_int;
    fn avcodec_flush_buffers(avctx: *mut Opaque);
    /// A new, blank packet, or null without memory.
    safe fn av_packet_alloc() -> *mut AVPacket;
    fn av_packet_free(pkt: *mut *mut AVPacket);
    fn av_packet_unref(pkt: *mut AVPacket);
    fn av_new_packet(pkt: *mut AVPacket, size: c_int) -> c_int;
    /// Memory of `size` bytes plus padding that the packet owns, or null without memory.
    fn av_packet_new_side_data(pkt: *mut AVPacket, kind: c_int, size: usize) -> *mut u8;
}

#[link(name = "avutil")]
unsafe extern "C" {
    safe fn avutil_version() -> c_uint;
    safe fn av_log_set_level(level: c_int);
    /// A new, blank frame, or null without memory.
    safe fn av_frame_alloc() -> *mut AVFrame;
    fn av_frame_free(frame: *mut *mut AVFrame);
    fn av_frame_unref(frame: *mut AVFrame);
    /// Zeroed memory for the library, or null.
    safe fn av_mallocz(size: usize) -> *mut c_void;
    fn av_strerror(errnum: c_int, errbuf: *mut c_char, errbuf_size: usize) -> c_int;
    fn av_opt_set_q(
        obj: *mut c_void,
        name: *const c_char,
        val: AVRational,
        search_flags: c_int,
    ) -> c_int;
}

/// An error of the library: its number and its text.
pub(crate) type AvError = (i32, String);

fn av_error(code: c_int) -> AvError {
    let mut buf = [0 as c_char; 128];
    // SAFETY: the buffer is 128 bytes long and that length is passed; the call writes a
    // NUL-terminated text into it, also for a number it does not know.
    let text = unsafe {
        av_strerror(code, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr())
    };
    (code, text.to_string_lossy().into_owned())
}

fn no_memory() -> AvError {
    (0, "out of memory".to_owned())
}

/// The libraries the helper runs with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Libraries {
    /// `(major, minor, micro)` of libavcodec and libavutil.
    pub versions: [(u32, u32, u32); 2],
    /// What libavcodec says about its license ("LGPL version 3 or later").
    pub license: String,
}

/// The versions and the license of the loaded libraries.
pub(crate) fn libraries() -> Libraries {
    let split = |v: c_uint| (v >> 16, (v >> 8) & 0xFF, v & 0xFF);
    // SAFETY: avcodec_license returns a static NUL-terminated string that lives for the whole
    // process and is never written to.
    let license = unsafe { CStr::from_ptr(avcodec_license()) }
        .to_string_lossy()
        .into_owned();
    Libraries {
        versions: [split(avcodec_version()), split(avutil_version())],
        license,
    }
}

/// Whether the loaded libraries are the major versions the structures above describe.
pub(crate) fn libraries_match() -> Result<(), String> {
    let got = libraries().versions;
    let want = [AVCODEC_MAJOR, AVUTIL_MAJOR];
    if got.iter().map(|v| v.0).eq(want) {
        Ok(())
    } else {
        Err(format!(
            "libavcodec {}, libavutil {} loaded; built for {}, {}",
            got[0].0, got[1].0, want[0], want[1]
        ))
    }
}

/// Whether the loaded libavcodec has the decoder `name`.
pub(crate) fn has_decoder(name: &str) -> bool {
    find_decoder(name).is_some()
}

fn find_decoder(name: &str) -> Option<NonNull<AVCodec>> {
    let name = CString::new(name).ok()?;
    // SAFETY: the name is NUL-terminated and lives across the call; the result is null or a
    // pointer to a static description of the library.
    let codec = unsafe { avcodec_find_decoder_by_name(name.as_ptr()) };
    NonNull::new(codec.cast_mut())
}

/// What [`Audio::receive`] found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Received {
    /// A block of sound: [`Audio::block`] is its view until [`Audio::release`].
    Frame,
    /// The decoder wants more packets first.
    Again,
    /// The decoder has handed out everything after [`Audio::send_end`].
    End,
}

/// One decoded block of sound as the decoder holds it.
pub(crate) struct Block<'a> {
    /// Time of the first frame in ticks of the stream's time base.
    pub pts: Option<i64>,
    /// Frames in the block, at least 1.
    pub frames: usize,
    /// Samples per second, within the limits of the protocol.
    pub rate: u32,
    /// Channels, 1 to 8.
    pub channels: u8,
    /// Which speakers, or 0 when the decoder names none (or not exactly its channels).
    pub channel_mask: u64,
    /// The decoder marks the block as damaged.
    pub corrupt: bool,
    /// How a sample is held.
    pub kind: SampleKind,
    /// The samples: `planes[..count]`, one slice with the frames interleaved or one per channel.
    pub planes: [&'a [u8]; AV_NUM_DATA_POINTERS],
    /// How many of `planes` are used: 1 or `channels`.
    pub count: usize,
}

/// One opened audio decoder.
///
/// Not `Send`: the library's context stays with the thread that opened it.
pub(crate) struct Audio {
    ctx: NonNull<Opaque>,
    packet: NonNull<AVPacket>,
    frame: NonNull<AVFrame>,
    decoder: &'static str,
}

impl Audio {
    /// Opens the decoder for `config`.
    ///
    /// # Errors
    /// The library's error number and text; 0 with a text for a failure outside the library.
    pub(crate) fn open(config: &AudioConfig) -> Result<Self, AvError> {
        libraries_match().map_err(|why| (0, why))?;
        av_log_set_level(AV_LOG_QUIET);
        let decoder = audio_proto::decoder_for(&config.codec)
            .ok_or_else(|| (0, format!("codec {} is not decoded", config.codec)))?;
        let codec = find_decoder(decoder)
            .ok_or_else(|| (0, format!("this libavcodec has no decoder {decoder}")))?;
        // SAFETY: `codec` points to a static description of the library.
        if unsafe { codec.as_ref() }.kind != AVMEDIA_TYPE_AUDIO {
            return Err((0, format!("{decoder} is no audio decoder")));
        }
        // Every number was checked against its limit when the configuration was read; all of
        // them fit a C int.
        let int = |value: u32| c_int::try_from(value).map_err(|_| (0, "number".to_owned()));
        let sample_rate = int(config.sample_rate)?;
        let channels = int(config.channels)?;
        let bits = int(config.bits_per_coded_sample)?;
        let block_align = int(config.block_align)?;
        let time_base = AVRational {
            num: int(config.time_base.0)?,
            den: int(config.time_base.1)?,
        };
        let extradata_size = c_int::try_from(config.extradata.len())
            .map_err(|_| (0, "codec configuration too large".to_owned()))?;

        // From here on `parts` frees what was made so far, on every return.
        let mut parts = Parts {
            ctx: ptr::null_mut(),
            packet: ptr::null_mut(),
            frame: ptr::null_mut(),
        };
        let mut par = avcodec_parameters_alloc();
        if par.is_null() {
            return Err(no_memory());
        }
        // SAFETY: `par` is a live structure of the library nobody else has. The codec
        // configuration is copied into memory of the library's allocator with the zeroed padding
        // the decoders read into (`av_mallocz` of size plus padding), and the parameters own it
        // from the moment the pointer is stored. A channel layout in the native order is plain
        // numbers (count and mask, nothing allocated), so it is written in place; a fresh layout
        // is "unspecified, no channels", which is what stays when the container named none. The
        // parameters are copied into the new context and freed, on every path (nothing in the
        // block returns early). `None` is "no memory".
        let made = unsafe {
            (*par).codec_type = AVMEDIA_TYPE_AUDIO;
            (*par).codec_id = codec.as_ref().id;
            (*par).sample_rate = sample_rate;
            (*par).bits_per_coded_sample = bits;
            (*par).block_align = block_align;
            if channels > 0 {
                (*par).ch_layout.nb_channels = channels;
                if config.channel_mask != 0 {
                    (*par).ch_layout.order = AV_CHANNEL_ORDER_NATIVE;
                    (*par).ch_layout.mask = config.channel_mask;
                }
            }
            let mut copied = true;
            if !config.extradata.is_empty() {
                let copy =
                    av_mallocz(config.extradata.len() + AV_INPUT_BUFFER_PADDING_SIZE).cast::<u8>();
                if copy.is_null() {
                    copied = false;
                } else {
                    ptr::copy_nonoverlapping(
                        config.extradata.as_ptr(),
                        copy,
                        config.extradata.len(),
                    );
                    (*par).extradata = copy;
                    (*par).extradata_size = extradata_size;
                }
            }
            if copied {
                parts.ctx = avcodec_alloc_context3(codec.as_ptr());
            }
            let rc = if parts.ctx.is_null() {
                None
            } else {
                Some(avcodec_parameters_to_context(parts.ctx, par))
            };
            avcodec_parameters_free(&raw mut par);
            rc
        };
        match made {
            None => return Err(no_memory()),
            Some(rc) if rc < 0 => return Err(av_error(rc)),
            Some(_) => {}
        }
        // SAFETY: the context is live and not open yet; the option name is NUL-terminated. The
        // context of a decoder has the option `pkt_timebase`: the unit of the times of the
        // packets, which the library needs to move the time of a block by the samples it throws
        // away. The decoder is opened with the codec the context was made for and no options.
        let opened = unsafe {
            let rc = av_opt_set_q(parts.ctx.cast(), c"pkt_timebase".as_ptr(), time_base, 0);
            if rc < 0 {
                rc
            } else {
                avcodec_open2(parts.ctx, codec.as_ptr(), ptr::null_mut())
            }
        };
        if opened < 0 {
            return Err(av_error(opened));
        }
        parts.packet = av_packet_alloc();
        parts.frame = av_frame_alloc();
        let (Some(ctx), Some(packet), Some(frame)) = (
            NonNull::new(parts.ctx),
            NonNull::new(parts.packet),
            NonNull::new(parts.frame),
        ) else {
            return Err(no_memory());
        };
        // Ownership moves to the `Audio`; `parts` must not free anything any more.
        parts.ctx = ptr::null_mut();
        parts.packet = ptr::null_mut();
        parts.frame = ptr::null_mut();
        Ok(Self {
            ctx,
            packet,
            frame,
            decoder,
        })
    }

    /// libavcodec's name of the decoder.
    pub(crate) const fn decoder(&self) -> &'static str {
        self.decoder
    }

    /// Hands one packet to the decoder. `Ok(false)` when it takes none before its sound was
    /// fetched ([`receive`](Self::receive)): offer the packet again then.
    ///
    /// # Errors
    /// The library's error number and text: the packet was not decoded, the decoder goes on.
    pub(crate) fn send(&mut self, wire: &WireAudioPacket<'_>) -> Result<bool, AvError> {
        let WirePacket {
            data,
            new_extradata,
            head,
        } = &wire.packet;
        if data.is_empty() {
            // An empty packet means "no more packets" to the library; a container can hold one.
            return Ok(true);
        }
        let size = c_int::try_from(data.len()).map_err(|_| av_error(AVERROR_EINVAL))?;
        // SAFETY: the packet belongs to this `Audio` and is blank (it is unreferenced after every
        // use). `av_new_packet` gives it a buffer of `size` bytes plus the zeroed padding; the
        // data is copied into exactly those bytes. `av_packet_new_side_data` returns null or a
        // buffer of the size asked for that the packet owns: the new codec configuration is
        // copied into one, and the samples to skip are written into the ten bytes of the other
        // (two little-endian `u32` and two reason bytes, as `AV_PKT_DATA_SKIP_SAMPLES` is laid
        // out). The context is open; the library copies or references what it needs before the
        // call returns, and the packet is blank again after.
        let rc = unsafe {
            let packet = self.packet.as_ptr();
            let rc = av_new_packet(packet, size);
            if rc < 0 {
                return Err(av_error(rc));
            }
            ptr::copy_nonoverlapping(data.as_ptr(), (*packet).data, data.len());
            if !new_extradata.is_empty() {
                let side =
                    av_packet_new_side_data(packet, AV_PKT_DATA_NEW_EXTRADATA, new_extradata.len());
                if side.is_null() {
                    av_packet_unref(packet);
                    return Err(no_memory());
                }
                ptr::copy_nonoverlapping(new_extradata.as_ptr(), side, new_extradata.len());
            }
            if wire.skip.start != 0 || wire.skip.end != 0 {
                let side =
                    av_packet_new_side_data(packet, AV_PKT_DATA_SKIP_SAMPLES, SKIP_SAMPLES_SIZE);
                if side.is_null() {
                    av_packet_unref(packet);
                    return Err(no_memory());
                }
                let mut bytes = [0u8; SKIP_SAMPLES_SIZE];
                bytes[0..4].copy_from_slice(&wire.skip.start.to_le_bytes());
                bytes[4..8].copy_from_slice(&wire.skip.end.to_le_bytes());
                ptr::copy_nonoverlapping(bytes.as_ptr(), side, SKIP_SAMPLES_SIZE);
            }
            (*packet).pts = head.pts.unwrap_or(AV_NOPTS_VALUE);
            (*packet).dts = head.dts.unwrap_or(AV_NOPTS_VALUE);
            (*packet).duration = head.duration.unwrap_or(0);
            let mut flags = 0;
            if head.key {
                flags |= AV_PKT_FLAG_KEY;
            }
            if head.corrupt {
                flags |= AV_PKT_FLAG_CORRUPT;
            }
            if head.discard {
                flags |= AV_PKT_FLAG_DISCARD;
            }
            (*packet).flags = flags;
            let rc = avcodec_send_packet(self.ctx.as_ptr(), packet);
            av_packet_unref(packet);
            rc
        };
        match rc {
            AVERROR_EAGAIN => Ok(false),
            rc if rc < 0 => Err(av_error(rc)),
            _ => Ok(true),
        }
    }

    /// Tells the decoder that no more packets come: it hands out what it holds, then
    /// [`Received::End`].
    pub(crate) fn send_end(&mut self) {
        // SAFETY: the context is open; a null packet is how the header says the end is signalled.
        // Saying it twice is an error of no consequence.
        unsafe { avcodec_send_packet(self.ctx.as_ptr(), ptr::null()) };
    }

    /// Fetches the next block of the decoder. The block before it is released.
    ///
    /// # Errors
    /// The library's error number and text: a block was lost, the decoder goes on.
    pub(crate) fn receive(&mut self) -> Result<Received, AvError> {
        // SAFETY: context and frame belong to this `Audio`; the call unreferences the frame
        // before it fills it.
        let rc = unsafe { avcodec_receive_frame(self.ctx.as_ptr(), self.frame.as_ptr()) };
        match rc {
            AVERROR_EAGAIN => Ok(Received::Again),
            AVERROR_EOF => Ok(Received::End),
            rc if rc < 0 => Err(av_error(rc)),
            _ => Ok(Received::Frame),
        }
    }

    /// The block the last [`receive`](Self::receive) returned.
    ///
    /// # Errors
    /// A text when the block is nothing the protocol carries (its sample format, its rate, its
    /// channels).
    pub(crate) fn block(&self) -> Result<Block<'_>, String> {
        // SAFETY: the frame belongs to this `Audio` and nothing writes it while `&self` is held
        // (the library only does inside calls that take `&mut self`).
        let frame = unsafe { self.frame.as_ref() };
        let (kind, planar) = match frame.format {
            AV_SAMPLE_FMT_S16 => (SampleKind::I16, false),
            AV_SAMPLE_FMT_S32 => (SampleKind::I32, false),
            AV_SAMPLE_FMT_FLT => (SampleKind::F32, false),
            AV_SAMPLE_FMT_S16P => (SampleKind::I16, true),
            AV_SAMPLE_FMT_S32P => (SampleKind::I32, true),
            AV_SAMPLE_FMT_FLTP => (SampleKind::F32, true),
            other => return Err(format!("sample format {other} is not carried")),
        };
        let Some(frames) = usize::try_from(frame.nb_samples).ok().filter(|n| *n >= 1) else {
            return Err(format!("a block of {} frames", frame.nb_samples));
        };
        let Some(rate) = u32::try_from(frame.sample_rate)
            .ok()
            .filter(|rate| (MIN_RATE..=MAX_RATE).contains(rate))
        else {
            return Err(format!("sample rate {}", frame.sample_rate));
        };
        let Some(channels) = u8::try_from(frame.ch_layout.nb_channels)
            .ok()
            .filter(|n| (1..=MAX_CHANNELS).contains(&u32::from(*n)))
        else {
            return Err(format!("{} channels", frame.ch_layout.nb_channels));
        };
        // The mask is only a mask in the native order; one that does not name exactly the
        // channels says nothing.
        let channel_mask = Some(frame.ch_layout.mask)
            .filter(|mask| {
                frame.ch_layout.order == AV_CHANNEL_ORDER_NATIVE
                    && mask.count_ones() == u32::from(channels)
            })
            .unwrap_or(0);
        let count = if planar { usize::from(channels) } else { 1 };
        let per_plane = if planar { 1 } else { usize::from(channels) };
        // At most 2^31 frames of 8 channels of 4 bytes: no overflow in 64 bits.
        let len = frames * per_plane * kind.bytes();
        let mut planes: [&[u8]; AV_NUM_DATA_POINTERS] = [&[]; AV_NUM_DATA_POINTERS];
        for (plane, data) in planes.iter_mut().zip(frame.data).take(count) {
            if data.is_null() {
                return Err("a block without samples".to_owned());
            }
            // SAFETY: an audio decoder hands out `nb_samples` samples of the frame's format per
            // plane: all channels interleaved in `data[0]`, or one channel in each of
            // `data[..channels]` (at most 8 channels here, so every plane has its pointer in
            // `data`). The memory is valid until the frame is unreferenced, which needs
            // `&mut self`.
            *plane = unsafe { std::slice::from_raw_parts(data, len) };
        }
        let pts = [frame.best_effort_timestamp, frame.pts]
            .into_iter()
            .find(|t| *t != AV_NOPTS_VALUE);
        Ok(Block {
            pts,
            frames,
            rate,
            channels,
            channel_mask,
            corrupt: frame.flags & AV_FRAME_FLAG_CORRUPT != 0,
            kind,
            planes,
            count,
        })
    }

    /// Gives the block of the last receive back to the decoder.
    pub(crate) fn release(&mut self) {
        // SAFETY: the frame belongs to this `Audio`; unref on a blank frame does nothing.
        unsafe { av_frame_unref(self.frame.as_ptr()) };
    }

    /// Drops everything the decoder holds: after a jump, and before packets follow an end.
    pub(crate) fn flush(&mut self) {
        self.release();
        // SAFETY: the context is open.
        unsafe { avcodec_flush_buffers(self.ctx.as_ptr()) };
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        drop(Parts {
            ctx: self.ctx.as_ptr(),
            packet: self.packet.as_ptr(),
            frame: self.frame.as_ptr(),
        });
    }
}

/// The pieces of a decoder, freed by the calls that made them.
struct Parts {
    ctx: *mut Opaque,
    packet: *mut AVPacket,
    frame: *mut AVFrame,
}

impl Drop for Parts {
    fn drop(&mut self) {
        // SAFETY: each pointer is null or the sole owner of what the matching allocation call
        // returned, and each of the three calls accepts a pointer to null.
        unsafe {
            av_frame_free(&raw mut self.frame);
            av_packet_free(&raw mut self.packet);
            avcodec_free_context(&raw mut self.ctx);
        }
    }
}
