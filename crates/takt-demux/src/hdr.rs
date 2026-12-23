// SPDX-License-Identifier: GPL-3.0-or-later
//! What a stream says about its brightness ([`HdrMetadata`]) and where its chroma samples lie
//! ([`ChromaLocation`]), out of the numbers and the side data of FFmpeg and over the wire.
//!
//! Both helpers use it: the container states these things once per stream (the side data of the
//! codec parameters), the bitstream with its pictures (the side data of a frame), and the content
//! of the two is the same structure of libavutil.

use takt_core::{ChromaLocation, HdrMetadata};
use takt_ipc::ProtocolError;
use takt_ipc::wire::{Reader, put_u32};

/// Bytes of an [`HdrMetadata`] on the wire.
pub const HDR_LEN: usize = 16;

/// The largest `MaxCLL` and `MaxFALL` there is: both are numbers of 16 bits (CTA-861.3).
pub const MAX_LIGHT_LEVEL: u32 = 0xFFFF;

/// The largest number FFmpeg has for a position of the chroma samples (`AVCHROMA_LOC_BOTTOM`).
pub const MAX_CHROMA_LOCATION: u32 = 6;

// Offsets in `AVMasteringDisplayMetadata` (libavutil 61, `layout/layout.c`): two fractions of two
// `int` each, and an `int` that says whether they are set.
const MIN_LUMINANCE: usize = 64;
const MAX_LUMINANCE: usize = 72;
const HAS_LUMINANCE: usize = 84;

/// The position of the chroma samples for FFmpeg's number (`AVChromaLocation`), which is the
/// `ChromaLocType` of H.273 plus one. 0 is unspecified: the left position then, which is what
/// H.264 and HEVC mean by saying nothing.
#[must_use]
pub const fn chroma_location_of(code: u32) -> ChromaLocation {
    match code {
        2 => ChromaLocation::Center,
        3 => ChromaLocation::TopLeft,
        4 => ChromaLocation::Top,
        5 => ChromaLocation::BottomLeft,
        6 => ChromaLocation::Bottom,
        _ => ChromaLocation::Left,
    }
}

fn int_at(bytes: &[u8], at: usize) -> Option<i32> {
    let bytes = bytes.get(at..)?.first_chunk::<4>()?;
    Some(i32::from_ne_bytes(*bytes))
}

/// The luminance of the fraction at `at` in 0.0001 cd/m², rounded; 0 when it is none, and never
/// more than the light PQ can state.
fn luminance_at(bytes: &[u8], at: usize) -> u32 {
    let (Some(num), Some(den)) = (int_at(bytes, at), int_at(bytes, at + 4)) else {
        return 0;
    };
    if num <= 0 || den <= 0 {
        return 0;
    }
    let (num, den) = (i64::from(num), i64::from(den));
    // At most 2^31 * 10^4 + 2^30: far inside 64 bits.
    let units = (num * 10_000 + den / 2) / den;
    u32::try_from(units).map_or(HdrMetadata::MASTERING_LIMIT, |units| {
        units.min(HdrMetadata::MASTERING_LIMIT)
    })
}

/// The metadata in the bytes of an `AVMasteringDisplayMetadata` and of an
/// `AVContentLightMetadata`, as the library lays them out in memory. What is missing, too short or
/// impossible says nothing; what is larger than its limit is cut to it.
#[must_use]
pub fn from_side_data(mastering: Option<&[u8]>, light: Option<&[u8]>) -> HdrMetadata {
    let mut hdr = HdrMetadata::default();
    if let Some(bytes) = mastering
        && int_at(bytes, HAS_LUMINANCE).is_some_and(|set| set != 0)
    {
        let (min, max) = (
            luminance_at(bytes, MIN_LUMINANCE),
            luminance_at(bytes, MAX_LUMINANCE),
        );
        // A display whose black is as bright as its white is none.
        if min < max {
            (hdr.mastering_min, hdr.mastering_max) = (min, max);
        }
    }
    if let Some(bytes) = light {
        let level =
            |at| int_at(bytes, at).map_or(0, |level| level.cast_unsigned().min(MAX_LIGHT_LEVEL));
        (hdr.max_cll, hdr.max_fall) = (level(0), level(4));
    }
    hdr
}

/// `stream`, and where it says nothing, `container`: the display and the content each for
/// themselves.
#[must_use]
pub const fn or_container(stream: HdrMetadata, container: HdrMetadata) -> HdrMetadata {
    let display = if stream.mastering_max == 0 {
        container
    } else {
        stream
    };
    let content = if stream.max_cll == 0 && stream.max_fall == 0 {
        container
    } else {
        stream
    };
    HdrMetadata {
        mastering_max: display.mastering_max,
        mastering_min: display.mastering_min,
        max_cll: content.max_cll,
        max_fall: content.max_fall,
    }
}

/// Appends `hdr` as [`HDR_LEN`] bytes.
pub fn put(out: &mut Vec<u8>, hdr: &HdrMetadata) {
    for value in [
        hdr.mastering_max,
        hdr.mastering_min,
        hdr.max_cll,
        hdr.max_fall,
    ] {
        put_u32(out, value);
    }
}

/// Reads what [`put`] wrote, every number checked against its limit.
///
/// # Errors
/// [`ProtocolError::Invalid`] for a number above its limit, [`ProtocolError::Truncated`].
pub fn read(r: &mut Reader<'_>) -> Result<HdrMetadata, ProtocolError> {
    let hdr = HdrMetadata {
        mastering_max: r.u32()?,
        mastering_min: r.u32()?,
        max_cll: r.u32()?,
        max_fall: r.u32()?,
    };
    if hdr.mastering_max > HdrMetadata::MASTERING_LIMIT
        || hdr.mastering_min > HdrMetadata::MASTERING_LIMIT
    {
        return Err(ProtocolError::Invalid("mastering luminance"));
    }
    if hdr.max_cll > MAX_LIGHT_LEVEL || hdr.max_fall > MAX_LIGHT_LEVEL {
        return Err(ProtocolError::Invalid("content light level"));
    }
    Ok(hdr)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `AVMasteringDisplayMetadata` with these luminances.
    fn mastering(min: (i32, i32), max: (i32, i32), set: i32) -> Vec<u8> {
        let mut bytes = vec![0xA5; 88];
        for (at, value) in [
            (64, min.0),
            (68, min.1),
            (72, max.0),
            (76, max.1),
            (84, set),
        ] {
            bytes[at..at + 4].copy_from_slice(&value.to_ne_bytes());
        }
        bytes
    }

    fn light(cll: u32, fall: u32) -> Vec<u8> {
        [cll.to_ne_bytes(), fall.to_ne_bytes()].concat()
    }

    #[test]
    fn side_data_of_the_library_becomes_whole_numbers() {
        let display = mastering((50, 10_000), (40_000_000, 10_000), 1);
        let hdr = from_side_data(Some(&display), Some(&light(1200, 300)));
        assert_eq!(
            hdr,
            HdrMetadata {
                mastering_max: 40_000_000,
                mastering_min: 50,
                max_cll: 1200,
                max_fall: 300,
            }
        );
        // Matroska states floats, which arrive as other fractions of the same value.
        let odd = mastering((1, 200), (1000, 1), 1);
        let hdr = from_side_data(Some(&odd), None);
        assert_eq!((hdr.mastering_min, hdr.mastering_max), (50, 10_000_000));
        assert_eq!((hdr.max_cll, hdr.max_fall), (0, 0));
        assert_eq!(from_side_data(None, None), HdrMetadata::default());
    }

    #[test]
    fn side_data_that_cannot_be_says_nothing_or_is_cut() {
        let nothing = HdrMetadata::default();
        for bytes in [
            mastering((50, 10_000), (1000, 1), 0),
            mastering((0, 1), (1000, 0), 1),
            mastering((0, 1), (-1000, 1), 1),
            mastering((1000, 1), (1000, 1), 1),
            mastering((0, 1), (i32::MIN, -1), 1),
            mastering((0, 1), (1000, 1), 1)[..84].to_vec(),
            Vec::new(),
        ] {
            assert_eq!(from_side_data(Some(&bytes), None), nothing, "{bytes:?}");
        }
        assert_eq!(from_side_data(None, Some(&[1, 2, 3])), nothing);
        let huge = from_side_data(
            Some(&mastering((0, 1), (i32::MAX, 1), 1)),
            Some(&light(u32::MAX, u32::MAX)),
        );
        assert_eq!(huge.mastering_max, HdrMetadata::MASTERING_LIMIT);
        assert_eq!((huge.max_cll, huge.max_fall), (0xFFFF, 0xFFFF));
        // What the helper cuts is what the parent takes.
        let mut wire = Vec::new();
        put(&mut wire, &huge);
        assert_eq!(wire.len(), HDR_LEN);
        assert_eq!(read(&mut Reader::new(&wire)), Ok(huge));
    }

    #[test]
    fn a_number_above_its_limit_is_refused() {
        for (at, limit, why) in [
            (0, HdrMetadata::MASTERING_LIMIT, "mastering luminance"),
            (4, HdrMetadata::MASTERING_LIMIT, "mastering luminance"),
            (8, MAX_LIGHT_LEVEL, "content light level"),
            (12, MAX_LIGHT_LEVEL, "content light level"),
        ] {
            let mut wire = [0u8; HDR_LEN];
            wire[at..at + 4].copy_from_slice(&limit.to_le_bytes());
            assert!(read(&mut Reader::new(&wire)).is_ok());
            wire[at..at + 4].copy_from_slice(&(limit + 1).to_le_bytes());
            assert_eq!(
                read(&mut Reader::new(&wire)),
                Err(ProtocolError::Invalid(why))
            );
        }
        assert_eq!(
            read(&mut Reader::new(&[0; HDR_LEN - 1])),
            Err(ProtocolError::Truncated)
        );
    }

    #[test]
    fn the_container_fills_each_half_the_stream_leaves_open() {
        let container = HdrMetadata {
            mastering_max: 10_000_000,
            mastering_min: 1,
            max_cll: 900,
            max_fall: 90,
        };
        let display = HdrMetadata {
            mastering_max: 40_000_000,
            mastering_min: 50,
            ..HdrMetadata::default()
        };
        let merged = or_container(display, container);
        assert_eq!(
            (merged.mastering_max, merged.mastering_min),
            (40_000_000, 50)
        );
        assert_eq!((merged.max_cll, merged.max_fall), (900, 90));
        assert_eq!(or_container(HdrMetadata::default(), container), container);
        assert_eq!(or_container(container, display), container);
    }

    #[test]
    fn positions_of_the_chroma_have_the_numbers_of_ffmpeg() {
        use ChromaLocation as C;
        assert_eq!(
            [0, 1, 2, 3, 4, 5, 6].map(chroma_location_of),
            [
                C::Left,
                C::Left,
                C::Center,
                C::TopLeft,
                C::Top,
                C::BottomLeft,
                C::Bottom
            ]
        );
        assert_eq!(chroma_location_of(u32::MAX), C::Left);
    }
}
