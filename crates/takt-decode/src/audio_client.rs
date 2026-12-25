// SPDX-License-Identifier: GPL-3.0-or-later
//! The audio decoder as the main program sees it: [`AudioDecoder`] starts the helper for one audio
//! stream, feeds it packets and hands out blocks of sound.
//!
//! It is [`Decoder`](crate::Decoder) with sound in place of pictures: the same window of packets,
//! the same serial per flush, the same end of a helper that lies. What comes out needs no pool:
//! a block is a `Vec<f32>` of bounded size, and [`AudioDecoder::recycle`] gives its memory back
//! for the blocks to come.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use takt_demux::{Packet, StreamInfo, StreamKind};
use takt_ipc::ProtocolError;
use takt_ipc::message::{Fault, kind as core_kind};
use takt_ipc::process::{Helper, HelperCommand, Limits};
use takt_ipc::ring::{RingReader, pause};

use crate::audio_intake::{AudioBlock, AudioIntake, AudioStats, AudioTaken};
use crate::audio_proto::{self, AudioConfig, SKIP_TAIL, Skip};
use crate::client::{DecodeError, MAX_QUIET_RECORDS, Sent, condemn, missing_libraries};
use crate::proto::{Configured, PACKET_TAIL, PacketHead};

/// File name of the audio helper program, without the `.exe` of Windows.
pub const AUDIO_HELPER_NAME: &str = "takt-audio-decode-helper";

/// The ring of an audio decoder unless [`AudioOptions::ring_capacity`] says otherwise: room for
/// several of the largest records (16 384 frames of 8 channels are half a mebibyte).
const RING: usize = 4 << 20;

/// How an audio stream is decoded.
#[derive(Debug, Clone)]
pub struct AudioOptions {
    /// The helper program.
    pub helper: PathBuf,
    /// The bounds of the helper. [`Limits::max_frame`] minus the 40 bytes of a packet's tail is
    /// the largest packet that is sent; [`Limits::max_record`] is set from the ring when the
    /// decoder opens.
    pub limits: Limits,
    /// Bytes of the ring the sound travels through, a power of two; `None` for 4 MiB.
    pub ring_capacity: Option<usize>,
    /// How long the helper has to open the decoder.
    pub open_timeout: Duration,
    /// Packets that may be on their way to the helper at once.
    pub window: u32,
}

impl AudioOptions {
    /// The defaults for the helper at `helper`: packets up to 1 MiB, 512 MiB of memory for the
    /// helper, 16 packets on their way.
    #[must_use]
    pub fn new(helper: impl Into<PathBuf>) -> Self {
        Self {
            helper: helper.into(),
            limits: Limits {
                max_frame: (1 << 20) + PACKET_TAIL + SKIP_TAIL,
                memory: Some(512 << 20),
                sandbox: true,
                ..Limits::default()
            },
            ring_capacity: None,
            open_timeout: Duration::from_secs(10),
            window: 16,
        }
    }

    /// The defaults for the helper that lies next to the running program, which is where an
    /// install puts it.
    ///
    /// # Errors
    /// When the path of the running program is not known.
    pub fn beside_current_exe() -> std::io::Result<Self> {
        let exe = std::env::current_exe()?;
        let dir = exe.parent().unwrap_or_else(|| Path::new("."));
        Ok(Self::new(dir.join(format!(
            "{AUDIO_HELPER_NAME}{}",
            std::env::consts::EXE_SUFFIX
        ))))
    }
}

/// What [`AudioDecoder::try_next`] found.
#[derive(Debug, PartialEq)]
pub enum AudioNext {
    /// The next block of sound, in the order of the stream.
    Block(AudioBlock),
    /// The decoder has handed out everything after [`AudioDecoder::drain`]. Handed out once.
    End,
    /// The helper has not delivered the next block yet.
    Idle,
}

/// One audio stream being decoded: the helper process and the ring its sound arrives through.
///
/// Dropping the decoder ends the helper.
#[derive(Debug)]
pub struct AudioDecoder {
    helper: Helper,
    ring: RingReader,
    intake: AudioIntake,
    decoder: String,
    window: u64,
    max_packet: usize,
    out: Vec<u8>,
    /// Set when the helper was caught lying: nothing it wrote is handed out any more.
    failed: Option<DecodeError>,
}

impl AudioDecoder {
    /// Starts a helper for the audio stream `stream` of a demuxer and waits until it has opened
    /// its decoder.
    ///
    /// # Errors
    /// [`DecodeError::Unsupported`] for a stream that is no sound or whose codec is not on the
    /// list ([`audio_proto::CODECS`]), [`DecodeError::Refused`] when the helper cannot open the
    /// decoder, [`DecodeError::Helper`] when the helper could not be started or did not survive.
    pub fn open(stream: &StreamInfo, options: &AudioOptions) -> Result<Self, DecodeError> {
        let Some(audio) = stream
            .audio
            .as_ref()
            .filter(|_| stream.kind == StreamKind::Audio)
        else {
            return Err(DecodeError::Unsupported(format!(
                "stream {} is no audio stream",
                stream.index
            )));
        };
        if audio_proto::decoder_for(&stream.codec).is_none() {
            return Err(DecodeError::Unsupported(format!("codec {}", stream.codec)));
        }
        // What the container says is a hint for the decoder; a number outside the limits says
        // nothing and is sent as "unknown".
        let within = |value: u32, max: u32| if value <= max { value } else { 0 };
        let sample_rate =
            if (audio_proto::MIN_RATE..=audio_proto::MAX_RATE).contains(&audio.sample_rate) {
                audio.sample_rate
            } else {
                0
            };
        let channels = within(audio.channels, audio_proto::MAX_CHANNELS);
        let unit = |value: i64| {
            u32::try_from(value)
                .ok()
                .filter(|v| (1..=audio_proto::MAX_TIME_BASE).contains(v))
        };
        let (Some(num), Some(den)) = (unit(stream.time_base.num()), unit(stream.time_base.den()))
        else {
            return Err(DecodeError::Unsupported(format!(
                "time base {}/{}",
                stream.time_base.num(),
                stream.time_base.den()
            )));
        };
        let config = AudioConfig {
            codec: stream.codec.clone(),
            extradata: stream.extradata.clone(),
            sample_rate,
            channels,
            channel_mask: if audio.channel_mask.count_ones() == channels {
                audio.channel_mask
            } else {
                0
            },
            bits_per_coded_sample: within(audio.bits_per_coded_sample, audio_proto::MAX_CODED_BITS),
            block_align: within(audio.block_align, audio_proto::MAX_BLOCK_ALIGN),
            time_base: (num, den),
        };
        let ring_capacity = options.ring_capacity.unwrap_or(RING);
        let mut limits = options.limits.clone();
        limits.max_record = ring_capacity;
        let (mut helper, ring) = HelperCommand::new(&options.helper, audio_proto::APP)
            .limits(limits)
            .ring_capacity(ring_capacity)
            .spawn_reading()
            .map_err(missing_libraries)?;
        helper.send(audio_proto::kind::CONFIGURE, 1, &config.encode())?;
        let reply = helper
            .recv(options.open_timeout)
            .map_err(missing_libraries)?;
        let configured = match reply.kind {
            audio_proto::kind::CONFIGURED => {
                Configured::parse(&reply.payload).map_err(|e| condemn(&helper, e))?
            }
            core_kind::FAULT => {
                let fault = Fault::parse(&reply.payload).map_err(|e| condemn(&helper, e))?;
                return Err(DecodeError::Refused {
                    code: fault.code,
                    text: fault.text,
                });
            }
            _ => {
                return Err(condemn(
                    &helper,
                    ProtocolError::Invalid("first frame of the audio decoder"),
                ));
            }
        };
        let max_packet = helper
            .limits()
            .max_frame
            .saturating_sub(PACKET_TAIL + SKIP_TAIL);
        Ok(Self {
            helper,
            ring,
            intake: AudioIntake::new(stream.time_base),
            decoder: configured.decoder,
            window: u64::from(options.window.max(1)),
            max_packet,
            out: Vec::new(),
            failed: None,
        })
    }

    /// What the operating system holds the helper to, as the helper reported it when it started
    /// ([`Limits::sandbox`]): the layers that hold, possibly none; `None` when it was not asked.
    #[must_use]
    pub const fn confinement(&self) -> Option<takt_ipc::message::Confinement> {
        self.helper.confinement()
    }

    /// Why less holds than was asked for, when the helper said so.
    #[must_use]
    pub fn confinement_refused(&self) -> Option<&str> {
        self.helper.confinement_refused()
    }

    /// libavcodec's name of the decoder the helper opened (`aac`, `opus`, `flac`).
    #[must_use]
    pub fn decoder_name(&self) -> &str {
        &self.decoder
    }

    /// The counters.
    #[must_use]
    pub const fn stats(&self) -> AudioStats {
        self.intake.stats()
    }

    /// The last error the decoder reported for a packet: the library's number and text.
    #[must_use]
    pub fn last_error(&self) -> Option<&(i32, String)> {
        self.intake.last_error()
    }

    /// Whether [`send`](Self::send) would take a packet now.
    #[must_use]
    pub const fn can_send(&self) -> bool {
        self.intake.in_flight() < self.window
    }

    /// Sends one packet of the stream to the helper, unless the window is full. The samples the
    /// container wants thrown away (`Packet::side_data.skip_samples`: the lead-in of a codec, the
    /// padding at the end) go with it.
    ///
    /// # Errors
    /// [`DecodeError::Helper`] when the helper is gone.
    pub fn send(&mut self, packet: &Packet) -> Result<Sent, DecodeError> {
        if let Some(err) = &self.failed {
            return Err(err.clone());
        }
        if !self.can_send() {
            return Ok(Sent::WindowFull);
        }
        let new_extradata = packet.side_data.new_extradata.as_deref().unwrap_or(&[]);
        if packet.data.len().saturating_add(new_extradata.len()) > self.max_packet {
            return Ok(Sent::TooLarge);
        }
        let head = PacketHead {
            serial: self.intake.serial(),
            pts: packet.pts.map(takt_core::Timestamp::ticks),
            dts: packet.dts.map(takt_core::Timestamp::ticks),
            duration: packet.duration.map(takt_core::Timestamp::ticks),
            key: packet.key,
            corrupt: packet.corrupt,
            discard: packet.discard,
        };
        let skip = packet
            .side_data
            .skip_samples
            .map_or_else(Skip::default, |skip| Skip {
                start: skip.start,
                end: skip.end,
            });
        self.out.clear();
        self.out.extend_from_slice(&packet.data);
        self.out.extend_from_slice(new_extradata);
        self.out.extend_from_slice(&head.tail(new_extradata.len()));
        self.out.extend_from_slice(&audio_proto::skip_tail(skip));
        self.helper.send(audio_proto::kind::PACKET, 0, &self.out)?;
        self.intake.sent();
        Ok(Sent::Taken)
    }

    /// Says that no more packets come for now: the helper hands out the sound the decoder still
    /// holds, then [`AudioNext::End`].
    ///
    /// # Errors
    /// [`DecodeError::Helper`] when the helper is gone.
    pub fn drain(&mut self) -> Result<(), DecodeError> {
        if let Some(err) = &self.failed {
            return Err(err.clone());
        }
        self.helper.send(audio_proto::kind::DRAIN, 0, &[])?;
        self.intake.drained();
        Ok(())
    }

    /// Drops everything the decoder holds (a jump): sound of packets sent before this call never
    /// comes out any more. Send the packets from the new position next.
    ///
    /// # Errors
    /// [`DecodeError::Helper`] when the helper is gone.
    pub fn flush(&mut self) -> Result<(), DecodeError> {
        if let Some(err) = &self.failed {
            return Err(err.clone());
        }
        let serial = self.intake.flush();
        self.helper
            .send(audio_proto::kind::FLUSH, 0, &audio_proto::flush(serial))?;
        Ok(())
    }

    /// Frames before `before` (in the time base of the stream) are counted
    /// ([`AudioStats::skipped_frames`]) and not handed out, until the next flush: the sound between
    /// the packet a jump landed on and its target, cut as exactly as the stream tells its time (the
    /// time of a block is a whole number of ticks: to the sample where a tick is a sample, as in
    /// MP4, to the millisecond in Matroska). Call it after
    /// [`flush`](Self::flush).
    pub const fn skip_before(&mut self, before: Option<takt_core::Timestamp>) {
        self.intake.skip_before(match before {
            Some(time) => Some(time.ticks()),
            None => None,
        });
    }

    /// Gives the memory of a block back for the blocks to come.
    pub fn recycle(&mut self, block: AudioBlock) {
        self.intake.recycle(block);
    }

    /// The next block if one is there.
    ///
    /// Does not wait; made to be polled by the thread that feeds the decoder. The samples are
    /// copied out of the shared memory after the end of their record was copied out and checked.
    ///
    /// # Errors
    /// [`DecodeError::Helper`] when the helper is gone. Records it wrote before are handed out
    /// first.
    pub fn try_next(&mut self) -> Result<AudioNext, DecodeError> {
        let mut quiet = 0;
        loop {
            // A helper that lied once is not listened to again.
            if let Some(err) = &self.failed {
                return Err(err.clone());
            }
            match self.ring.pending() {
                Ok(0) => {
                    self.helper.check()?;
                    return Ok(AudioNext::Idle);
                }
                Ok(_) => {}
                Err(err) => return Err(self.fail(err)),
            }
            let taken = match self.ring.peek() {
                Ok(Some(record)) => {
                    let taken = self.intake.accept(&record);
                    // Whatever it was, it has been copied out: its room is the helper's again.
                    record.finish();
                    taken
                }
                Ok(None) => return Ok(AudioNext::Idle),
                Err(err) => Err(err),
            };
            match taken {
                Ok(AudioTaken::Block(block)) => return Ok(AudioNext::Block(block)),
                Ok(AudioTaken::End) => return Ok(AudioNext::End),
                Ok(AudioTaken::Nothing) => {
                    quiet += 1;
                    if quiet >= MAX_QUIET_RECORDS {
                        return Ok(AudioNext::Idle);
                    }
                }
                Err(err) => return Err(self.fail(err)),
            }
        }
    }

    /// The next block or the end, waiting at most `timeout` for it; [`AudioNext::Idle`] when
    /// neither came in that time.
    ///
    /// # Errors
    /// As [`try_next`](Self::try_next).
    pub fn next(&mut self, timeout: Duration) -> Result<AudioNext, DecodeError> {
        let deadline = Instant::now() + timeout;
        let mut attempt = 0;
        loop {
            let next = self.try_next()?;
            if !matches!(next, AudioNext::Idle) || Instant::now() >= deadline {
                return Ok(next);
            }
            pause(attempt);
            attempt = attempt.saturating_add(1);
        }
    }

    /// Ends the helper for a lie and remembers it: every later call returns this error.
    fn fail(&mut self, err: ProtocolError) -> DecodeError {
        let err = condemn(&self.helper, err);
        self.failed = Some(err.clone());
        err
    }

    /// The process id of the helper.
    #[must_use]
    pub const fn helper_pid(&self) -> u32 {
        self.helper.pid()
    }

    /// Ends the helper in good order and returns its exit code, if it left by itself.
    #[must_use]
    pub fn close(self) -> Option<i32> {
        self.helper.shutdown()
    }
}
