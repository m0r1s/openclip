//! The video formats of the clips: H.264, HEVC and AV1.
//!
//! An encoder gives a stream. In an MP4 file each picture has another form, and the parameters of the decoder are in
//! the index. This module makes both for HEVC and AV1. H.264 is in mp4.rs.
//!
//! The parameters are three byte rows, as for H.264: `sps`, `pps`, and a third one. HEVC has its `vps` there.
//! AV1 has only its sequence header, in `sps`. The first byte tells the format, so nobody else must keep it.

use crate::h264::{unescape, BitReader};
use crate::mp4::{annexb_to_avcc, each_nal, picture, u16b};
use windows::core::GUID;
use windows::Win32::Media::MediaFoundation::{MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Format {
    H264,
    Hevc,
    Av1,
}

/// In the order of the settings.
pub const ALL: [(Format, &str); 3] = [(Format::H264, "H.264"), (Format::Hevc, "HEVC"), (Format::Av1, "AV1")];

/// The setting before the user chooses a format: AV1 where the PC can record and play it, else H.264.
pub const AUTO: u32 = 3;

/// Is this AV1 encoder good enough for the automatic choice? Those of AMD can make only some heights: 1080 lines
/// become 1082, with two black ones. The user can still choose it.
pub fn good_av1(name: &str) -> bool {
    !name.starts_with("AMD")
}

/// The number of the format for a setting. `av1` = this PC can record and play AV1.
pub fn choose(setting: u32, av1: bool) -> u32 {
    match setting {
        AUTO.. => 2 * av1 as u32,
        n => n,
    }
}

impl Format {
    /// The number in the settings.
    pub fn of(n: u32) -> Format {
        ALL.get(n as usize).map_or(Format::H264, |f| f.0)
    }

    pub fn name(self) -> &'static str {
        ALL[self as usize].1
    }

    pub fn id(self) -> GUID {
        [MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_AV1][self as usize]
    }

    /// The format of a stream with these first parameters.
    fn tell(sps: &[u8]) -> Format {
        match sps.first() {
            Some(0x42) => Format::Hevc,
            Some(&SEQUENCE) => Format::Av1,
            _ => Format::H264,
        }
    }
}

/// Is all there that a decoder needs?
pub fn ready(sps: &[u8], pps: &[u8]) -> bool {
    sps.len() >= 4 && (!pps.is_empty() || Format::tell(sps) == Format::Av1)
}

fn keep(to: &mut Vec<u8>, new: &[u8]) {
    if to.as_slice() != new {
        *to = new.to_vec();
    }
}

/// Convert one picture of the encoder to the form of an MP4 file. The parameters go to `sps`, `pps` and `vps`.
/// Returns true for a keyframe.
pub fn frame(f: Format, src: &[u8], out: &mut Vec<u8>, sps: &mut Vec<u8>, pps: &mut Vec<u8>, vps: &mut Vec<u8>) -> bool {
    let mut key = false;
    match f {
        Format::H264 => return annexb_to_avcc(src, out, sps, pps),
        Format::Hevc => each_nal(src, &mut |nal| match nal[0] >> 1 & 63 {
            32 => keep(vps, nal),
            33 => keep(sps, nal),
            34 => keep(pps, nal),
            35 => {} // access unit delimiter
            t => {
                key |= (16..=21).contains(&t);
                out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                out.extend_from_slice(nal);
            }
        }),
        Format::Av1 => {
            let mut at = 0;
            while let Some((kind, data, end)) = obu(src, at) {
                match kind {
                    // The start of a picture, a second header of it, and bytes without a use.
                    2 | 7 | 15 => {}
                    _ => {
                        if kind == 1 && end - data < 128 {
                            keep(sps, &[&[SEQUENCE, (end - data) as u8], &src[data..end]].concat());
                        }
                        // A picture header: it is not one from before, and its type is 0.
                        key |= matches!(kind, 3 | 6) && src.get(data).is_some_and(|b| b & 0xe0 == 0);
                        out.extend_from_slice(&src[at..end]);
                    }
                }
                at = end;
            }
        }
    }
    key
}

/// The first byte of the sequence header, as this module keeps it: with its size.
const SEQUENCE: u8 = 0x0a;

/// The part of an AV1 stream at `at`: its kind, where its data begins, and its end.
fn obu(d: &[u8], at: usize) -> Option<(u8, usize, usize)> {
    let h = *d.get(at)?;
    let mut data = at + 1 + (h >> 2 & 1) as usize;
    let mut end = d.len();
    if h & 2 != 0 {
        let (mut n, mut shift) = (0, 0);
        loop {
            let b = *d.get(data)?;
            data += 1;
            n |= (b as usize & 127) << shift;
            shift += 7;
            if b < 128 {
                break;
            }
            if shift > 28 {
                return None;
            }
        }
        end = data + n;
    }
    (h & 0x80 == 0 && data <= end && end <= d.len()).then_some((h >> 3 & 15, data, end))
}

/// Is this picture complete? After a power cut there can be zeros in its place.
pub fn whole(sps: &[u8], d: &[u8]) -> bool {
    let mut i = 0;
    let f = Format::tell(sps);
    while i < d.len() {
        i = match f {
            Format::Av1 => match obu(d, i) {
                Some((1.., _, end)) => end,
                _ => return false,
            },
            _ => {
                // The first byte of HEVC can be 0, the second one not.
                let (n, first) = (d.get(i..i + 4), d.get(i + 4 + (f == Format::Hevc) as usize));
                let n = n.map_or(0, |n| u32::from_be_bytes(n.try_into().unwrap()) as usize);
                if n == 0 || first.map_or(true, |b| *b == 0) {
                    return false;
                }
                i.saturating_add(4 + n)
            }
        };
    }
    i == d.len()
}

/// The box with the format of the picture track. None: it is H.264.
pub fn entry(w: u32, h: u32, sps: &[u8], pps: &[u8], vps: &[u8]) -> Option<Vec<u8>> {
    match Format::tell(sps) {
        Format::H264 => None,
        Format::Hevc => Some(picture(b"hvc1", w, h, b"hvcC", &hvcc(sps, pps, vps))),
        Format::Av1 => Some(picture(b"av01", w, h, b"av1C", &av1c(sps))),
    }
}

/// The parameters of an HEVC decoder. The pictures have 8 bits and 4:2:0 colours: OpenClip makes no others.
fn hvcc(sps: &[u8], pps: &[u8], vps: &[u8]) -> Vec<u8> {
    let raw = unescape(sps);
    let mut m = vec![1];
    // Profile and level: 12 bytes, after the 2 bytes of the header and the one with the number of layers.
    m.extend_from_slice(raw.get(3..15).unwrap_or(&[0; 12]));
    let nested = raw.get(2).map_or(0, |b| b & 1);
    m.extend_from_slice(&[0xf0, 0, 0xfc, 0xfd, 0xf8, 0xf8, 0, 0, 1 << 3 | nested << 2 | 3, 3]);
    for (kind, set) in [(32, vps), (33, sps), (34, pps)] {
        m.extend_from_slice(&[0x80 | kind, 0, 1]);
        u16b(&mut m, set.len() as u16);
        m.extend_from_slice(set);
    }
    m
}

/// The same for AV1.
fn av1c(sequence: &[u8]) -> Vec<u8> {
    // Level 31 means "not known".
    let (profile, level, tier) = levels(sequence).unwrap_or((0, 31, 0));
    let mut m = vec![0x81, (profile << 5 | level) as u8, (tier << 7) as u8 | 0x0c, 0];
    m.extend_from_slice(sequence);
    m
}

/// Profile, level and tier of a sequence header.
fn levels(sequence: &[u8]) -> Option<(u32, u32, u32)> {
    let (_, data, end) = obu(sequence, 0)?;
    let mut r = BitReader { data: &sequence[data..end], pos: 0 };
    let profile = r.bits(3)?;
    r.bit()?;
    if r.bit()? != 0 {
        return Some((profile, r.bits(5)?, 0)); // a header for one picture
    }
    if r.bit()? != 0 {
        // The clock of the stream.
        r.bits(32)?;
        r.bits(32)?;
        if r.bit()? != 0 {
            r.ue()?;
        }
        if r.bit()? != 0 {
            r.bits(5)?;
            r.bits(32)?;
            r.bits(10)?;
        }
    }
    r.bits(1 + 5 + 12)?;
    let level = r.bits(5)?;
    Some((profile, level, if level > 7 { r.bit()? } else { 0 }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()).collect()
    }

    // What the encoders of an RTX 4060 Ti give for 1080p60, and the box that ffmpeg makes from it.
    const VPS: &str = "40010c01ffff21600000030090000003000003007bac09";
    const SPS: &str = "42010121600000030090000003000003007ba003c0801107cb96b4a421192e30142000002080000003008000001e04";
    const PPS: &str = "4401c0f7c0cc90";
    const HVCC: &str = "0121600000009000000000007bf000fcfdf8f800000f03a00001001740010c01ffff21600000030090000003000003007bac09a10001002f42010121600000030090000003000003007ba003c0801107cb96b4a421192e30142000002080000003008000001e04a2000100074401c0f7c0cc90";
    const SEQ: &str = "0a0f0000004eabbfc37e0010cc81010082";

    #[test]
    fn hevc() {
        let start = [0, 0, 0, 1];
        let src = [&start[..], &[0x46, 1, 0x50], &start, &hex(VPS), &start, &hex(SPS), &start, &hex(PPS), &start, &[0x26, 1, 9, 9], &[0, 0, 1], &[0x26, 1, 8]].concat();
        let (mut out, mut sps, mut pps, mut vps) = (vec![], vec![], vec![], vec![]);
        assert!(frame(Format::Hevc, &src, &mut out, &mut sps, &mut pps, &mut vps));
        assert_eq!((&sps, &pps, &vps), (&hex(SPS), &hex(PPS), &hex(VPS)));
        assert_eq!(out, [0, 0, 0, 4, 0x26, 1, 9, 9, 0, 0, 0, 3, 0x26, 1, 8]);
        assert!(ready(&sps, &pps) && !ready(&sps, &[]) && whole(&sps, &out));
        assert!(!whole(&sps, &out[..14]) && !whole(&sps, &[0; 64]));
        assert_eq!(hvcc(&sps, &pps, &vps), hex(HVCC));
        // A picture between keyframes. Its first byte can be 0.
        out.clear();
        assert!(!frame(Format::Hevc, &[0, 0, 0, 1, 0, 1, 5], &mut out, &mut sps, &mut pps, &mut vps));
        assert!(whole(&sps, &out) && sps == hex(SPS));
    }

    #[test]
    fn av1() {
        let (mut out, mut sps, mut pps, mut vps) = (vec![], vec![], vec![], vec![]);
        let src = [&[0x12, 0][..], &hex(SEQ), &[0x32, 3, 0x10, 9, 9]].concat();
        assert!(frame(Format::Av1, &src, &mut out, &mut sps, &mut pps, &mut vps));
        assert_eq!((&sps, &out[..]), (&hex(SEQ), &src[2..]));
        assert!(ready(&sps, &pps) && pps.is_empty() && vps.is_empty());
        assert_eq!(av1c(&sps), [&[0x81, 9, 0x8c, 0][..], &hex(SEQ)].concat());
        assert!(whole(&sps, &out) && !whole(&sps, &out[..out.len() - 1]) && !whole(&sps, &[0; 64]));
        // A picture between keyframes. Its OBU has no size: it goes to the end.
        out.clear();
        assert!(!frame(Format::Av1, &[0x12, 0, 0x30, 0x30, 9], &mut out, &mut sps, &mut pps, &mut vps));
        assert_eq!(out, [0x30, 0x30, 9]);
        // Damaged data must not stop the program.
        for n in 0..src.len() {
            frame(Format::Av1, &src[..n], &mut out, &mut sps, &mut pps, &mut vps);
            levels(&src[..n]);
        }
        frame(Format::Av1, &[0x0a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff], &mut out, &mut sps, &mut pps, &mut vps);
    }

    #[test]
    fn the_parameters_tell_the_format() {
        for (sps, name) in [("67640020", None), (SPS, Some(b"hvc1")), (SEQ, Some(b"av01"))] {
            let e = entry(1920, 1080, &hex(sps), &[], &[]);
            assert_eq!(e.as_ref().map(|e| &e[20..24]), name.map(|n| &n[..]));
        }
        assert_eq!([(0, true), (1, false), (2, false), (AUTO, true), (AUTO, false)].map(|(s, av1)| choose(s, av1)), [0, 1, 2, 2, 0]);
        assert_eq!([0, 1, 2, 9].map(|n| Format::of(n).name()), ["H.264", "HEVC", "AV1", "H.264"]);
    }
}
