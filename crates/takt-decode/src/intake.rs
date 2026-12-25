// SPDX-License-Identifier: GPL-3.0-or-later
//! What the main program does with a record of the decode helper: check it, count it, and copy
//! its picture into a frame of the [`FramePool`].
//!
//! [`Intake`] is the part of the decoder that holds no process and no shared memory, only the
//! rules: so the tests and the fuzz harness ([`crate::fuzzing`]) run exactly the code that reads
//! the bytes of a real helper.
//!
//! # The pool
//!
//! Pictures land in frames of a [`FramePool`] of fixed size. The pool is made with the first
//! picture and made anew when the stream changes its size, format or colour; it never grows.
//! When every frame of it is out, the next picture stays in the ring: [`Intake::ready`] says so
//! and counts it ([`DecodeStats::pool_exhausted`]), and nothing is allocated in its place. The
//! helper then finds the ring full and stops taking packets, so the wait reaches back to the
//! demuxer by itself.
//!
//! # One copy, and no byte twice
//!
//! A record is read where it lies ([`Source`]: the shared memory, or plain bytes in tests), and the
//! helper may change it while that happens. So its end is copied out first, once, and checked as
//! that copy; then the rows of the planes go straight into the frame. No byte is read a second
//! time: what was checked is what is used, and samples are data, whatever they are.

use std::time::Instant;

use takt_core::{
    FrameMeta, FramePool, HdrMetadata, PixelFormat, PooledFrame, Rational, Timestamp, VideoFrame,
};
use takt_ipc::ProtocolError;
use takt_ipc::ring::PendingRecord;

use crate::proto::{
    Ending, FRAME_TAIL, FrameHead, Layout, MAX_TAIL, UNCARRIED_FORMAT, WireFormat, error_text,
    parse_ending,
};

/// Where the bytes of a record are copied from.
///
/// Two reads of the same bytes may give different bytes, because the helper may write them in
/// between: [`Intake`] reads every byte at most once.
pub trait Source {
    /// Bytes of the record. Does not change.
    fn len(&self) -> usize;

    /// Whether the record has no bytes.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fills `out` with the bytes from `offset` on.
    ///
    /// # Errors
    /// [`ProtocolError::Truncated`] when that range is not inside the record.
    fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<(), ProtocolError>;
}

impl Source for PendingRecord<'_> {
    fn len(&self) -> usize {
        PendingRecord::len(self)
    }

    fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<(), ProtocolError> {
        PendingRecord::read_at(self, offset, out)
    }
}

impl Source for [u8] {
    fn len(&self) -> usize {
        <[u8]>::len(self)
    }

    fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<(), ProtocolError> {
        let from = offset
            .checked_add(out.len())
            .and_then(|end| self.get(offset..end))
            .ok_or(ProtocolError::Truncated)?;
        out.copy_from_slice(from);
        Ok(())
    }
}

/// The counters of a decoder. Numbers only, cheap to copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DecodeStats {
    /// Packets sent to the helper.
    pub packets: u64,
    /// Pictures copied into a frame of the pool.
    pub frames: u64,
    /// Packets the decoder could not decode (the stream went on).
    pub errors: u64,
    /// Pictures in a pixel format the protocol does not carry ([`Intake::uncarried_format`]).
    pub uncarried: u64,
    /// Records from before a flush that were thrown away.
    pub stale: u64,
    /// Pictures from before the target of a jump that were not copied ([`Intake::skip_before`]).
    pub skipped: u64,
    /// Times a picture was ready and every frame of the pool was out. Counted once per wait, not
    /// once per look: it is the number of stalls, and the measure of a consumer that does not
    /// keep up.
    pub pool_exhausted: u64,
    /// Pools made: 1 for a stream that keeps its size, format and colour.
    pub pools: u64,
    /// Nanoseconds spent copying pictures out of the shared memory into frames of the pool, in
    /// all: the one copy a picture takes in this process.
    pub copy_nanos: u64,
    /// Bytes of pictures copied into frames, in all.
    pub copied_bytes: u64,
}

/// A decoded picture in a frame of the pool. Dropping it gives the frame back.
#[derive(Debug)]
pub struct Decoded {
    /// The picture. Its timestamp is the one of the packet, in the time base of the stream; the
    /// start of that base when [`Decoded::timed`] is false.
    pub frame: PooledFrame,
    /// Whether the stream gave the picture a timestamp.
    pub timed: bool,
    /// The picture is a keyframe.
    pub key: bool,
    /// The decoder marks the picture as damaged.
    pub corrupt: bool,
    /// Matrix coefficients (ITU-T H.273) for the way from Y'CbCr to R'G'B', 2 for unspecified.
    pub matrix: u8,
}

/// What a record turned out to be.
#[derive(Debug)]
pub enum Taken {
    /// A picture.
    Frame(Decoded),
    /// The decoder has handed out everything after a drain.
    End,
    /// Nothing to hand on: a count, an error that was counted, a record from before a flush.
    Nothing,
}

/// The rules of the reading side of a decoder.
#[derive(Debug)]
pub struct Intake {
    time_base: Rational,
    layout: Layout,
    pool_frames: usize,
    pool: Option<(FrameMeta, FramePool)>,
    /// A frame taken from the pool for the next picture.
    spare: Option<PooledFrame>,
    /// Whether the last look found the pool empty: the stall is counted once.
    starved: bool,
    serial: u32,
    /// The packets taken as the end record of this serial counted them, once it has come: no picture
    /// follows until the helper takes another packet, or until the next flush.
    ended: Option<u64>,
    sent: u64,
    consumed: u64,
    /// Pictures with a timestamp below this many ticks are counted and not copied.
    skip_before: Option<i64>,
    /// What the container says about the colour, for what the bitstream leaves unspecified:
    /// range, primaries, transfer, matrix.
    container: [u8; 4],
    /// What it says beyond that: the position of the chroma samples (0 is unspecified) and the
    /// brightness.
    container_detail: (u8, HdrMetadata),
    stats: DecodeStats,
    last_error: Option<(i32, String)>,
    uncarried: Option<String>,
    /// One row of each chroma plane on its way to being interleaved; at most a row of the largest
    /// picture each, and kept.
    rows: Vec<u8>,
}

impl Intake {
    /// The rules for a stream with the time base `time_base`, whose pictures go into pools of
    /// `pool_frames` frames (at least one) laid out as `layout`.
    #[must_use]
    pub fn new(time_base: Rational, layout: Layout, pool_frames: usize) -> Self {
        Self {
            time_base,
            layout,
            pool_frames: pool_frames.max(1),
            pool: None,
            spare: None,
            starved: false,
            serial: 0,
            ended: None,
            sent: 0,
            consumed: 0,
            skip_before: None,
            container: [0, 2, 2, 2],
            container_detail: (0, HdrMetadata::default()),
            stats: DecodeStats::default(),
            last_error: None,
            uncarried: None,
            rows: Vec::new(),
        }
    }

    /// What the container says about the colour of the stream: FFmpeg's number of the range (1
    /// limited, 2 full, 0 unspecified) and the code points of ITU-T H.273 for primaries, transfer
    /// and matrix (2 is unspecified). A picture is read by what its bitstream says; where that
    /// says nothing, by this.
    pub const fn container_color(&mut self, range: u8, primaries: u8, transfer: u8, matrix: u8) {
        self.container = [range, primaries, transfer, matrix];
    }

    /// What the container says about the position of the chroma samples (FFmpeg's
    /// `AVChromaLocation`, 0 is unspecified) and the brightness of the stream; used like
    /// [`container_color`](Self::container_color).
    pub const fn container_detail(&mut self, chroma: u8, hdr: HdrMetadata) {
        self.container_detail = (chroma, hdr);
    }

    /// The counters.
    #[must_use]
    pub const fn stats(&self) -> DecodeStats {
        self.stats
    }

    /// The serial records must carry to be taken.
    #[must_use]
    pub const fn serial(&self) -> u32 {
        self.serial
    }

    /// Packets sent that the helper has not taken yet.
    #[must_use]
    pub const fn in_flight(&self) -> u64 {
        self.sent - self.consumed
    }

    /// Counts a packet as sent.
    pub const fn sent(&mut self) {
        self.sent += 1;
        self.stats.packets += 1;
    }

    /// Starts a new serial (a flush) and returns it: records of the old one are thrown away from
    /// here on. A limit of [`skip_before`](Self::skip_before) ends with it.
    pub const fn flush(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        self.ended = None;
        self.skip_before = None;
        self.serial
    }

    /// Pictures with a timestamp below `ticks` (in the time base of the stream) are counted and
    /// thrown away without being copied: what a decoder puts out between the keyframe a jump
    /// landed on and the target of the jump. `None` takes every picture again.
    pub const fn skip_before(&mut self, ticks: Option<i64>) {
        self.skip_before = ticks;
    }

    /// Frames of the current pool that are out, and its size; `(0, size)` before the first
    /// picture.
    #[must_use]
    pub fn pool(&self) -> (usize, usize) {
        let out = self.pool.as_ref().map_or(0, |(_, pool)| pool.in_flight());
        // The frame held for the next picture is not out yet.
        (
            out.saturating_sub(usize::from(self.spare.is_some())),
            self.pool_frames,
        )
    }

    /// The last error the decoder reported for a packet: the library's number and text.
    #[must_use]
    pub fn last_error(&self) -> Option<&(i32, String)> {
        self.last_error.as_ref()
    }

    /// FFmpeg's name of the first pixel format of this stream that the protocol does not carry:
    /// no picture in it comes. `None` while there was none. The name is text of the helper, cut
    /// to what such a name consists of.
    #[must_use]
    pub fn uncarried_format(&self) -> Option<&str> {
        self.uncarried.as_deref()
    }

    /// Whether a frame is at hand for the next picture. `false` when every frame of the pool is
    /// out: the record then stays where it is, and the stall is counted. Before the first picture
    /// there is no pool to run dry.
    pub fn ready(&mut self) -> bool {
        let Some((_, pool)) = &mut self.pool else {
            return true;
        };
        if self.spare.is_none() {
            self.spare = pool.acquire(Timestamp::zero(self.time_base));
        }
        if self.spare.is_some() {
            self.starved = false;
            return true;
        }
        if !self.starved {
            self.starved = true;
            self.stats.pool_exhausted += 1;
        }
        false
    }

    /// Takes one record, copying out of it what is needed and nothing twice. Call
    /// [`ready`](Self::ready) first.
    ///
    /// # Errors
    /// A [`ProtocolError`] for a record that is not the protocol or counts that cannot be: the
    /// helper has lied and is to be ended.
    pub fn accept<S: Source + ?Sized>(&mut self, record: &S) -> Result<Taken, ProtocolError> {
        let mut end = [0u8; MAX_TAIL];
        let end = &mut end[..record.len().min(MAX_TAIL)];
        let before_end = record.len() - end.len();
        record.read_at(before_end, end)?;
        let (serial, consumed, ending) = parse_ending(end, record.len())?;
        // The text of an error counts as part of the check, also in a record from before a flush.
        let error = match ending {
            Ending::Error { code, text_len } => {
                // What `end` does not hold of the text is read, the rest is there already.
                let mut text = vec![0u8; text_len.min(before_end)];
                record.read_at(0, &mut text)?;
                text.extend_from_slice(&end[..text_len - text.len()]);
                Some((code, error_text(&text)?))
            }
            _ => None,
        };
        // The count runs through every record, also the ones from before a flush.
        if consumed < self.consumed || consumed > self.sent {
            return Err(ProtocolError::Invalid("packets taken"));
        }
        self.consumed = consumed;
        if serial != self.serial {
            self.stats.stale += 1;
            return Ok(Taken::Nothing);
        }
        match ending {
            Ending::Status => Ok(Taken::Nothing),
            Ending::End => {
                self.ended = Some(consumed);
                Ok(Taken::End)
            }
            Ending::Error {
                code: UNCARRIED_FORMAT,
                ..
            } => {
                self.stats.uncarried += 1;
                if self.uncarried.is_none() {
                    self.uncarried = error.map(|(_, text)| format_name(&text));
                }
                Ok(Taken::Nothing)
            }
            Ending::Error { .. } => {
                self.stats.errors += 1;
                self.last_error = error;
                Ok(Taken::Nothing)
            }
            // A drained decoder has nothing more to say until it takes another packet: the helper
            // then flushes by itself and keeps the serial.
            Ending::Frame(_) if self.ended.is_some_and(|end| consumed <= end) => {
                Err(ProtocolError::Invalid("picture after the end"))
            }
            Ending::Frame(head) => self.frame(&head, record),
        }
    }

    fn frame<S: Source + ?Sized>(
        &mut self,
        head: &FrameHead,
        record: &S,
    ) -> Result<Taken, ProtocolError> {
        if let (Some(limit), Some(pts)) = (self.skip_before, head.pts)
            && pts < limit
        {
            self.stats.skipped += 1;
            return Ok(Taken::Nothing);
        }
        // What the bitstream leaves open, the container may know.
        let stated = |frame: u8, container: u8| {
            if frame == 0 || frame == 2 {
                container
            } else {
                frame
            }
        };
        let head = &FrameHead {
            range: if head.range == 0 {
                self.container[0]
            } else {
                head.range
            },
            primaries: stated(head.primaries, self.container[1]),
            transfer: stated(head.transfer, self.container[2]),
            matrix: stated(head.matrix, self.container[3]),
            chroma: if head.chroma == 0 {
                self.container_detail.0
            } else {
                head.chroma
            },
            hdr: takt_demux::hdr::or_container(head.hdr, self.container_detail.1),
            ..*head
        };
        let color = head.color();
        let meta = FrameMeta {
            width: head.width,
            height: head.height,
            format: head.format.pixel_format(self.layout),
            primaries: color.primaries,
            transfer: color.transfer,
            range: color.range,
            // Set with every picture below: it may change where the memory stays the same.
            detail: takt_core::ColorDetail::default(),
            pts: Timestamp::zero(self.time_base),
        };
        if self.pool.as_ref().is_none_or(|(known, _)| *known != meta) {
            // The stream changed (or begins): a pool for the new pictures. Frames of the old one
            // that are still out go back to it and are freed with it.
            self.spare = None;
            self.pool = Some((meta, FramePool::new(meta, self.pool_frames)));
            self.stats.pools += 1;
        }
        let mut frame = match (self.spare.take(), &mut self.pool) {
            (Some(frame), _) => frame,
            (None, Some((_, pool))) => pool
                .acquire(meta.pts)
                // A new pool has a frame unless the geometry cannot be allocated; a known pool
                // has one because `ready` held it.
                .ok_or(ProtocolError::Invalid("no frame for the picture"))?,
            (None, None) => return Err(ProtocolError::Invalid("no frame for the picture")),
        };
        let started = Instant::now();
        copy_planes(head, record, self.layout, frame.get_mut(), &mut self.rows)?;
        self.stats.copy_nanos = self
            .stats
            .copy_nanos
            .saturating_add(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX));
        self.stats.copied_bytes = self
            .stats
            .copied_bytes
            .saturating_add(head.body_len() as u64);
        self.stats.frames += 1;
        frame.get_mut().set_color_detail(head.color_detail());
        if let Some(ticks) = head.pts {
            frame
                .get_mut()
                .set_pts(Timestamp::new(ticks, self.time_base));
        }
        Ok(Taken::Frame(Decoded {
            frame,
            timed: head.pts.is_some(),
            key: head.key,
            corrupt: head.corrupt,
            matrix: head.matrix,
        }))
    }
}

/// Copies the planes of the frame record `record` into `frame`, whose geometry must be the one
/// `head` states for `layout`. Every row is read once, straight into its place; only chroma that is
/// interleaved on the way goes through `scratch`, a row at a time.
///
/// # Errors
/// [`ProtocolError::Invalid`] when the frame is not the one for this picture.
pub fn copy_planes<S: Source + ?Sized>(
    head: &FrameHead,
    record: &S,
    layout: Layout,
    frame: &mut VideoFrame,
    scratch: &mut Vec<u8>,
) -> Result<(), ProtocolError> {
    let wrong = ProtocolError::Invalid("frame for another picture");
    let format = head.format.pixel_format(layout);
    let meta = *frame.meta();
    if meta.width != head.width || meta.height != head.height || meta.format != format {
        return Err(wrong);
    }
    if record.len().checked_sub(FRAME_TAIL) != Some(head.body_len()) {
        return Err(ProtocolError::Invalid("length of the planes"));
    }
    let start = [0, head.plane_len(0), head.plane_len(0) + head.plane_len(1)];
    let stride = head.stride.map(|s| s as usize);
    let row = [0, 1, 2].map(|plane| head.format.plane(plane, head.width, head.height).0);
    let semi_planar = matches!(format, PixelFormat::Nv12 | PixelFormat::P010);
    let wide = head.format == WireFormat::Yuv420P10;

    let planes_to_copy = if semi_planar { 1 } else { 3 };
    for plane in 0..planes_to_copy {
        let to_stride = frame.stride(plane).ok_or(wrong.clone())?;
        if frame.row_bytes(plane) != Some(row[plane]) {
            return Err(wrong);
        }
        let to = frame.plane_mut(plane).ok_or(wrong.clone())?;
        for (y, to) in to.chunks_mut(to_stride).enumerate() {
            let to = &mut to[..row[plane]];
            record.read_at(start[plane] + y * stride[plane], to)?;
            if semi_planar && wide {
                widen(to);
            }
        }
    }
    if semi_planar {
        let to_stride = frame.stride(1).ok_or(wrong.clone())?;
        if frame.row_bytes(1) != Some(row[1] * 2) {
            return Err(wrong);
        }
        let to = frame.plane_mut(1).ok_or(wrong)?;
        scratch.resize(row[1] * 2, 0);
        let (cb, cr) = scratch.split_at_mut(row[1]);
        for (y, to) in to.chunks_mut(to_stride).enumerate() {
            record.read_at(start[1] + y * stride[1], cb)?;
            record.read_at(start[2] + y * stride[2], cr)?;
            if wide {
                interleave_wide(cb, cr, &mut to[..row[1] * 2]);
            } else {
                interleave(cb, cr, &mut to[..row[1] * 2]);
            }
        }
    }
    Ok(())
}

/// The name of a pixel format out of the text of a record: small letters, digits and underscores,
/// 32 at most; `unknown` when nothing is left.
fn format_name(text: &str) -> String {
    let name: String = text
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
        .take(32)
        .collect();
    if name.is_empty() {
        "unknown".to_owned()
    } else {
        name
    }
}

/// `cb` and `cr` side by side, sample by sample: the chroma plane of NV12.
fn interleave(cb: &[u8], cr: &[u8], to: &mut [u8]) {
    let (pairs, _) = to.as_chunks_mut::<2>();
    for ((pair, &cb), &cr) in pairs.iter_mut().zip(cb).zip(cr) {
        *pair = [cb, cr];
    }
}

/// A sample of 10 bits in the low bits of a little-endian word, as P010 holds it: in the high
/// bits. Bits above the tenth are not a sample (the bytes are foreign) and are cut off.
fn p010(sample: [u8; 2]) -> [u8; 2] {
    let value = u16::from_le_bytes(sample) & 0x03FF;
    (value << 6).to_le_bytes()
}

/// Moves a row of 10-bit samples into the high bits, in place: the luma plane of P010.
fn widen(row: &mut [u8]) {
    let (samples, _) = row.as_chunks_mut::<2>();
    for sample in samples {
        *sample = p010(*sample);
    }
}

/// The chroma plane of P010: `cb` and `cr` side by side, each in the high bits of its word.
fn interleave_wide(cb: &[u8], cr: &[u8], to: &mut [u8]) {
    let (quads, _) = to.as_chunks_mut::<4>();
    let (cb, _) = cb.as_chunks::<2>();
    let (cr, _) = cr.as_chunks::<2>();
    for ((quad, cb), cr) in quads.iter_mut().zip(cb).zip(cr) {
        let (cb, cr) = (p010(*cb), p010(*cr));
        *quad = [cb[0], cb[1], cr[0], cr[1]];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{end_tail, error_tail, status_record};
    use std::cell::RefCell;

    const BASE: Rational = Rational::lit(1, 25);

    /// A record of a `width` by `height` picture whose sample at plane `p`, row `y`, column `x`
    /// is `p * 100 + y * 10 + x`; strides are a few bytes more than a row, the padding is 255.
    fn picture(format: WireFormat, width: u32, height: u32, serial: u32, consumed: u64) -> Vec<u8> {
        let mut head = FrameHead {
            serial,
            consumed,
            pts: Some(i64::try_from(consumed).unwrap()),
            width,
            height,
            format,
            stride: [0; 3],
            range: 1,
            primaries: 1,
            transfer: 1,
            matrix: 1,
            chroma: 0,
            hdr: HdrMetadata::default(),
            key: consumed == 1,
            corrupt: false,
        };
        let mut body = Vec::new();
        for (plane, stride) in head.stride.iter_mut().enumerate() {
            let (row, rows) = format.plane(plane, width, height);
            *stride = u32::try_from(row + 3 + plane).unwrap();
            for y in 0..rows {
                for x in 0..row / format.sample_bytes() {
                    let value = u16::try_from(plane * 100 + y * 10 + x).unwrap();
                    if format.sample_bytes() == 2 {
                        body.extend_from_slice(&value.to_le_bytes());
                    } else {
                        body.push(u8::try_from(value).unwrap());
                    }
                }
                if y + 1 < rows {
                    body.resize(body.len() + 3 + plane, 255);
                }
            }
        }
        assert_eq!(body.len(), head.body_len());
        body.extend_from_slice(&head.tail());
        body
    }

    fn take(intake: &mut Intake, record: &[u8]) -> Decoded {
        assert!(intake.ready());
        match intake.accept(record).unwrap() {
            Taken::Frame(decoded) => decoded,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_planar_picture_lands_row_by_row_without_its_padding() {
        let mut intake = Intake::new(BASE, Layout::Planar, 2);
        intake.sent();
        let decoded = take(&mut intake, &picture(WireFormat::Yuv420P8, 5, 3, 0, 1));
        let frame = decoded.frame.get();
        assert_eq!(frame.meta().format, PixelFormat::Yuv420P);
        assert_eq!(frame.meta().pts, Timestamp::new(1, BASE));
        assert!(decoded.timed && decoded.key);
        assert_eq!(decoded.matrix, 1);
        let stride = frame.stride(0).unwrap();
        assert_eq!(&frame.plane(0).unwrap()[..5], &[0, 1, 2, 3, 4]);
        assert_eq!(
            &frame.plane(0).unwrap()[2 * stride..2 * stride + 5],
            &[20, 21, 22, 23, 24]
        );
        let stride = frame.stride(1).unwrap();
        assert_eq!(
            &frame.plane(1).unwrap()[stride..stride + 3],
            &[110, 111, 112]
        );
        assert_eq!(&frame.plane(2).unwrap()[..3], &[200, 201, 202]);
        assert_eq!(intake.stats().frames, 1);
        assert_eq!(intake.stats().pools, 1);
        // Luma 2 strides of 8 and a row of 5, chroma a stride (7, then 8) and a row of 3.
        assert_eq!(intake.stats().copied_bytes, (8 * 2 + 5) + (7 + 3) + (8 + 3));
    }

    #[test]
    fn a_semi_planar_picture_gets_its_chroma_interleaved() {
        let mut intake = Intake::new(BASE, Layout::SemiPlanar, 2);
        intake.sent();
        let decoded = take(&mut intake, &picture(WireFormat::Yuv420P8, 5, 3, 0, 1));
        let frame = decoded.frame.get();
        assert_eq!(frame.meta().format, PixelFormat::Nv12);
        assert_eq!(&frame.plane(0).unwrap()[..5], &[0, 1, 2, 3, 4]);
        let stride = frame.stride(1).unwrap();
        assert_eq!(
            &frame.plane(1).unwrap()[..6],
            &[100, 200, 101, 201, 102, 202]
        );
        assert_eq!(
            &frame.plane(1).unwrap()[stride..stride + 6],
            &[110, 210, 111, 211, 112, 212]
        );
    }

    #[test]
    fn ten_bits_move_into_the_high_bits_of_p010() {
        let mut intake = Intake::new(BASE, Layout::SemiPlanar, 2);
        intake.sent();
        let decoded = take(&mut intake, &picture(WireFormat::Yuv420P10, 4, 2, 0, 1));
        let frame = decoded.frame.get();
        assert_eq!(frame.meta().format, PixelFormat::P010);
        let word = |plane: &[u8], at: usize| u16::from_le_bytes([plane[at * 2], plane[at * 2 + 1]]);
        let luma = frame.plane(0).unwrap();
        assert_eq!(word(luma, 3), 3 << 6);
        let stride = frame.stride(0).unwrap();
        assert_eq!(word(&luma[stride..], 2), 12 << 6);
        let chroma = frame.plane(1).unwrap();
        assert_eq!(
            [
                word(chroma, 0),
                word(chroma, 1),
                word(chroma, 2),
                word(chroma, 3)
            ],
            [100 << 6, 200 << 6, 101 << 6, 201 << 6]
        );
        // Bits above the tenth are no sample.
        assert_eq!(p010([0xFF, 0xFF]), (0x03FFu16 << 6).to_le_bytes());

        // Planar keeps the words as they came.
        let mut planar = Intake::new(BASE, Layout::Planar, 1);
        planar.sent();
        let decoded = take(&mut planar, &picture(WireFormat::Yuv420P10, 4, 2, 0, 1));
        assert_eq!(decoded.frame.get().meta().format, PixelFormat::Yuv420P10);
        assert_eq!(word(decoded.frame.get().plane(0).unwrap(), 3), 3);
    }

    #[test]
    fn an_empty_pool_holds_the_picture_back_and_is_counted_once() {
        let mut intake = Intake::new(BASE, Layout::Planar, 2);
        for _ in 0..4 {
            intake.sent();
        }
        let first = take(&mut intake, &picture(WireFormat::Yuv420P8, 4, 4, 0, 1));
        let second = take(&mut intake, &picture(WireFormat::Yuv420P8, 4, 4, 0, 2));
        assert_eq!(intake.pool(), (2, 2));
        // Both frames are out: the next picture has to wait, however often it is asked for.
        for _ in 0..5 {
            assert!(!intake.ready());
        }
        assert_eq!(intake.stats().pool_exhausted, 1);
        assert_eq!(intake.stats().pools, 1, "no second pool, no new frame");
        let address = first.frame.get().plane(0).unwrap().as_ptr();
        drop(first);
        // The frame that came back is the one the next picture lands in.
        let third = take(&mut intake, &picture(WireFormat::Yuv420P8, 4, 4, 0, 3));
        assert_eq!(third.frame.get().plane(0).unwrap().as_ptr(), address);
        assert!(!intake.ready());
        assert_eq!(intake.stats().pool_exhausted, 2, "a second stall");
        drop(second);
        drop(third);
        assert!(intake.ready());
        assert_eq!(intake.pool(), (0, 2));
    }

    #[test]
    fn a_stream_that_changes_its_size_gets_a_new_pool() {
        let mut intake = Intake::new(BASE, Layout::Planar, 1);
        intake.sent();
        intake.sent();
        let small = take(&mut intake, &picture(WireFormat::Yuv420P8, 4, 4, 0, 1));
        // The one frame of the old pool is out, and the new picture is of another size: it gets
        // the first frame of a new pool.
        assert!(!intake.ready());
        let record = picture(WireFormat::Yuv420P8, 8, 6, 0, 2);
        let Taken::Frame(large) = intake.accept(&record[..]).unwrap() else {
            panic!("no frame");
        };
        assert_eq!(large.frame.get().meta().width, 8);
        assert_eq!(small.frame.get().meta().width, 4);
        assert_eq!(intake.stats().pools, 2);
    }

    #[test]
    fn records_from_before_a_flush_are_thrown_away_but_counted() {
        let mut intake = Intake::new(BASE, Layout::Planar, 2);
        intake.sent();
        intake.sent();
        assert_eq!(intake.in_flight(), 2);
        assert_eq!(intake.flush(), 1);
        let stale = picture(WireFormat::Yuv420P8, 4, 4, 0, 1);
        assert!(matches!(intake.accept(&stale[..]).unwrap(), Taken::Nothing));
        assert_eq!(
            intake.in_flight(),
            1,
            "the packet counts as taken all the same"
        );
        assert_eq!(intake.stats().stale, 1);
        assert_eq!(intake.stats().frames, 0);
        assert!(matches!(
            intake.accept(&status_record(1, 2)[..]).unwrap(),
            Taken::Nothing
        ));
        assert_eq!(intake.in_flight(), 0);
        assert!(matches!(
            intake.accept(&end_tail(1, 2)[..]).unwrap(),
            Taken::End
        ));
        let mut error = b"bad".to_vec();
        error.extend_from_slice(&error_tail(1, 2, -22));
        assert!(matches!(intake.accept(&error[..]).unwrap(), Taken::Nothing));
        assert_eq!(intake.stats().errors, 1);
        assert_eq!(intake.last_error(), Some(&(-22, "bad".to_owned())));
    }

    #[test]
    fn pictures_before_the_target_of_a_jump_are_counted_and_not_copied() {
        let mut intake = Intake::new(BASE, Layout::Planar, 1);
        for _ in 0..3 {
            intake.sent();
        }
        intake.skip_before(Some(3));
        // Timestamps 1 and 2 lie before the target: no frame is used for them.
        for consumed in 1..=2 {
            let record = picture(WireFormat::Yuv420P8, 4, 4, 0, consumed);
            assert!(matches!(
                intake.accept(&record[..]).unwrap(),
                Taken::Nothing
            ));
        }
        assert_eq!(intake.stats().skipped, 2);
        assert_eq!(intake.stats().frames, 0);
        assert_eq!(intake.stats().pools, 0);
        let third = take(&mut intake, &picture(WireFormat::Yuv420P8, 4, 4, 0, 3));
        assert_eq!(third.frame.get().meta().pts, Timestamp::new(3, BASE));
        // A flush ends the limit.
        intake.flush();
        intake.skip_before(Some(9));
        intake.flush();
        intake.sent();
        drop(third);
        take(&mut intake, &picture(WireFormat::Yuv420P8, 4, 4, 2, 4));
    }

    #[test]
    fn the_container_says_what_the_bitstream_leaves_open() {
        let mut record = picture(WireFormat::Yuv420P8, 4, 4, 0, 1);
        // A bitstream that names its matrix and nothing else.
        let at = record.len() - crate::proto::FRAME_TAIL;
        record[at + 57..at + 61].copy_from_slice(&[0, 2, 2, 6]);
        let mut intake = Intake::new(BASE, Layout::Planar, 2);
        intake.sent();
        intake.sent();
        intake.container_color(2, 9, 16, 9);
        let decoded = take(&mut intake, &record);
        let meta = *decoded.frame.get().meta();
        assert_eq!(meta.primaries, takt_core::ColorPrimaries::Bt2020);
        assert_eq!(meta.transfer, takt_core::TransferFunction::Pq);
        assert_eq!(meta.range, takt_core::ColorRange::Full);
        assert_eq!(decoded.matrix, 6, "the bitstream named it");
        // A bitstream that names everything is believed.
        let named = picture(WireFormat::Yuv420P8, 4, 4, 0, 2);
        let decoded = take(&mut intake, &named);
        assert_eq!(
            decoded.frame.get().meta().primaries,
            takt_core::ColorPrimaries::Bt709
        );
        assert_eq!(
            decoded.frame.get().meta().range,
            takt_core::ColorRange::Limited
        );
    }

    #[test]
    fn the_detail_of_the_colour_follows_every_picture_in_the_same_pool() {
        use takt_core::{ChromaLocation, MatrixCoefficients};
        let stated = |consumed: u64, chroma: u8, max_cll: u32| {
            let mut record = picture(WireFormat::Yuv420P8, 4, 4, 0, consumed);
            let at = record.len() - crate::proto::FRAME_TAIL;
            record[at + 48..at + 52].copy_from_slice(&max_cll.to_le_bytes());
            record[at + 62] = chroma;
            record
        };
        let mut intake = Intake::new(BASE, Layout::Planar, 1);
        intake.sent();
        intake.sent();
        let container = HdrMetadata {
            mastering_max: 40_000_000,
            mastering_min: 50,
            max_cll: 700,
            max_fall: 100,
        };
        intake.container_detail(3, container);
        let detail = |decoded: Decoded| decoded.frame.get().meta().detail;
        // The bitstream names the position and its light, the container the display.
        let first = detail(take(&mut intake, &stated(1, 2, 1500)));
        assert_eq!(first.chroma, ChromaLocation::Center);
        assert_eq!(first.matrix, Some(MatrixCoefficients::Bt709));
        assert_eq!(first.hdr.mastering_max, 40_000_000);
        assert_eq!(first.hdr.max_cll, 1500);
        // The next one says nothing: the container again, not what the frame held before.
        let second = detail(take(&mut intake, &stated(2, 0, 0)));
        assert_eq!(second.chroma, ChromaLocation::TopLeft);
        assert_eq!(second.hdr, container);
        assert_eq!(intake.stats().pools, 1, "nothing about the memory changed");
    }

    #[test]
    fn a_helper_that_counts_packets_nobody_sent_has_lied() {
        let mut intake = Intake::new(BASE, Layout::Planar, 2);
        intake.sent();
        assert_eq!(
            intake.accept(&status_record(0, 2)[..]).unwrap_err(),
            ProtocolError::Invalid("packets taken")
        );
        intake.accept(&status_record(0, 1)[..]).unwrap();
        // The count never runs backwards.
        assert_eq!(
            intake.accept(&status_record(0, 0)[..]).unwrap_err(),
            ProtocolError::Invalid("packets taken")
        );
    }

    #[test]
    fn a_picture_after_the_end_is_a_lie_until_a_new_packet_or_a_flush() {
        let mut intake = Intake::new(BASE, Layout::Planar, 2);
        intake.sent();
        intake.sent();
        let end = crate::proto::end_tail(0, 1);
        assert!(matches!(intake.accept(&end[..]), Ok(Taken::End)));
        // A second drain may be answered with a second end.
        assert!(matches!(intake.accept(&end[..]), Ok(Taken::End)));
        let record = picture(WireFormat::Yuv420P8, 4, 4, 0, 1);
        assert_eq!(
            intake.accept(&record[..]).unwrap_err(),
            ProtocolError::Invalid("picture after the end")
        );
        // After a flush the helper decodes again.
        let serial = intake.flush();
        let again = picture(WireFormat::Yuv420P8, 4, 4, serial, 1);
        assert!(matches!(intake.accept(&again[..]), Ok(Taken::Frame(_))));
    }

    #[test]
    fn a_packet_after_the_drain_makes_its_pictures_valid_without_a_flush() {
        // The helper flushes by itself when a packet follows a drain, and keeps the serial.
        let mut intake = Intake::new(BASE, Layout::Planar, 2);
        intake.sent();
        let end = crate::proto::end_tail(0, 1);
        assert!(matches!(intake.accept(&end[..]), Ok(Taken::End)));
        intake.sent();
        let record = picture(WireFormat::Yuv420P8, 4, 4, 0, 2);
        assert!(matches!(intake.accept(&record[..]), Ok(Taken::Frame(_))));
    }

    #[test]
    fn a_packet_sent_before_the_end_is_read_makes_its_pictures_valid_too() {
        let mut intake = Intake::new(BASE, Layout::Planar, 2);
        intake.sent();
        intake.sent();
        let end = crate::proto::end_tail(0, 1);
        assert!(matches!(intake.accept(&end[..]), Ok(Taken::End)));
        let record = picture(WireFormat::Yuv420P8, 4, 4, 0, 2);
        assert!(matches!(intake.accept(&record[..]), Ok(Taken::Frame(_))));
    }

    #[test]
    fn a_frame_of_another_geometry_is_not_written_to() {
        let record = picture(WireFormat::Yuv420P8, 4, 4, 0, 1);
        let (_, _, Ending::Frame(head)) =
            parse_ending(&record[record.len() - MAX_TAIL..], record.len()).unwrap()
        else {
            panic!("no frame");
        };
        let copy = |record: &[u8], layout, frame: &mut VideoFrame| {
            copy_planes(&head, record, layout, frame, &mut Vec::new())
        };
        let meta = |width, format| FrameMeta {
            width,
            height: 4,
            format,
            primaries: takt_core::ColorPrimaries::Bt709,
            transfer: takt_core::TransferFunction::Bt709,
            range: takt_core::ColorRange::Limited,
            detail: takt_core::ColorDetail::default(),
            pts: Timestamp::zero(BASE),
        };
        let mut other = VideoFrame::alloc(meta(6, PixelFormat::Yuv420P)).unwrap();
        assert!(copy(&record, Layout::Planar, &mut other).is_err());
        let mut nv12 = VideoFrame::alloc(meta(4, PixelFormat::Nv12)).unwrap();
        assert!(copy(&record, Layout::Planar, &mut nv12).is_err());
        assert!(copy(&record, Layout::SemiPlanar, &mut nv12).is_ok());
        assert!(copy(&record[1..], Layout::SemiPlanar, &mut nv12).is_err());
        assert!(copy(&[], Layout::SemiPlanar, &mut nv12).is_err());
    }

    /// A record in memory the helper keeps writing to: every byte that was read is another one the
    /// next time, and the reads are counted.
    struct Hostile {
        bytes: RefCell<Vec<u8>>,
        reads: RefCell<Vec<u32>>,
    }

    impl Hostile {
        fn new(bytes: &[u8]) -> Self {
            Self {
                bytes: RefCell::new(bytes.to_vec()),
                reads: RefCell::new(vec![0; bytes.len()]),
            }
        }
    }

    impl Source for Hostile {
        fn len(&self) -> usize {
            self.reads.borrow().len()
        }

        fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<(), ProtocolError> {
            self.bytes.borrow()[..].read_at(offset, out)?;
            for at in offset..offset + out.len() {
                self.bytes.borrow_mut()[at] ^= 0xFF;
                self.reads.borrow_mut()[at] += 1;
            }
            Ok(())
        }
    }

    #[test]
    fn no_byte_of_a_record_is_read_twice() {
        let mut records = vec![status_record(0, 1).to_vec(), end_tail(0, 1).to_vec()];
        // Texts that fit into the copy of the end, just do not, and lie mostly in front of it.
        for len in [0, 5, 28, 29, 48, 512] {
            let mut record = vec![b'x'; len];
            record.extend_from_slice(&error_tail(0, 1, -5));
            records.push(record);
        }
        for format in WireFormat::ALL {
            records.push(picture(format, 5, 3, 0, 1));
        }
        for record in &records {
            for layout in [Layout::Planar, Layout::SemiPlanar] {
                let hostile = Hostile::new(record);
                assert_eq!(outcome(&hostile, layout), outcome(&record[..], layout));
                let reads = hostile.reads.borrow();
                assert!(reads.iter().all(|n| *n <= 1), "{reads:?}");
                assert_eq!(reads.last(), Some(&1));
            }
        }
    }

    #[test]
    fn a_format_that_is_not_carried_is_named_once_and_is_no_error_of_a_packet() {
        let refused = |text: &str, consumed| {
            let mut record = text.as_bytes().to_vec();
            record.extend_from_slice(&error_tail(0, consumed, UNCARRIED_FORMAT));
            record
        };
        let mut intake = Intake::new(BASE, Layout::Planar, 1);
        assert_eq!(intake.uncarried_format(), None);
        for (at, name) in ["gray", "gray", "gbrp"].into_iter().enumerate() {
            intake.sent();
            let taken = intake.accept(&refused(name, at as u64 + 1)[..]).unwrap();
            assert!(matches!(taken, Taken::Nothing));
        }
        assert_eq!(intake.uncarried_format(), Some("gray"));
        assert_eq!((intake.stats().uncarried, intake.stats().errors), (3, 0));
        assert_eq!(intake.last_error(), None);
        // The name is foreign text, and it ends up in front of a person.
        let long = "x".repeat(100);
        for (text, name) in [
            ("yuva420p10le", "yuva420p10le"),
            ("<b>Click HERE!", "blick"),
            ("", "unknown"),
            (&long[..], &long[..32]),
        ] {
            let mut intake = Intake::new(BASE, Layout::Planar, 1);
            intake.sent();
            intake.accept(&refused(text, 1)[..]).unwrap();
            assert_eq!(intake.uncarried_format(), Some(name), "{text}");
        }
    }

    /// The planes and the error that come out of one record.
    fn outcome<S: Source + ?Sized>(
        record: &S,
        layout: Layout,
    ) -> (Vec<Vec<u8>>, Option<(i32, String)>) {
        let mut intake = Intake::new(BASE, layout, 1);
        intake.sent();
        let planes = match intake.accept(record).unwrap() {
            Taken::Frame(decoded) => {
                let frame = decoded.frame.get();
                (0..3)
                    .filter_map(|plane| frame.plane(plane).map(<[u8]>::to_vec))
                    .collect()
            }
            _ => Vec::new(),
        };
        (planes, intake.last_error().cloned())
    }

    #[test]
    fn the_text_of_an_error_arrives_whole_wherever_the_end_begins() {
        for len in [0usize, 1, 27, 28, 29, 48, 100, 512] {
            let text: String = (0..len)
                .map(|i| char::from(b'a' + u8::try_from(i % 26).unwrap()))
                .collect();
            let mut record = text.clone().into_bytes();
            record.extend_from_slice(&error_tail(0, 0, -7));
            let mut intake = Intake::new(BASE, Layout::Planar, 1);
            assert!(matches!(intake.accept(&record[..]), Ok(Taken::Nothing)));
            assert_eq!(intake.last_error(), Some(&(-7, text)), "{len}");
        }
    }
}
