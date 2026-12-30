//! Minimal MP4 writer: one video track (H.264, or see codec.rs) and up to four AAC audio tracks.
//!
//! The clip is complete in RAM at save time. Thus the index (`moov`) goes
//! before the data (`mdat`), and players can start the clip at once.

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

/// One encoded video frame in MP4 form (each NAL unit has a 4-byte length).
#[derive(Clone)]
pub struct Frame {
    pub data: crate::ring::Data,
    pub key: bool,
    pub index: u64,
}

/// The place of the next 0 0 1 at or after `from`. Looks at each third byte only: when that one
/// is larger than 1, no start code can touch it. This runs over all bytes of the recording.
pub fn start_code(src: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while let Some(c) = src.get(i + 2) {
        match c {
            0 => i += 1,
            1 if src[i] == 0 && src[i + 1] == 0 => return Some(i),
            _ => i += 3,
        }
    }
    None
}

/// The NAL units of a stream with start codes (Annex B): H.264 or HEVC.
pub fn each_nal(src: &[u8], f: &mut dyn FnMut(&[u8])) {
    let mut start = start_code(src, 0).map(|i| i + 3);
    while let Some(s) = start {
        // Find the next start code, or the end.
        let code = start_code(src, s);
        let mut end = code.unwrap_or(src.len());
        let next = code.map(|i| i + 3);
        // Zero bytes before a start code are not part of the NAL unit.
        while end > s && src[end - 1] == 0 {
            end -= 1;
        }
        if end > s {
            f(&src[s..end]);
        }
        start = next;
    }
}

/// Convert one H.264 access unit from Annex B (start codes) to MP4 form.
/// SPS and PPS go to `sps`/`pps` and not to `out`. Returns true for a keyframe.
pub fn annexb_to_avcc(src: &[u8], out: &mut Vec<u8>, sps: &mut Vec<u8>, pps: &mut Vec<u8>) -> bool {
    let mut key = false;
    each_nal(src, &mut |nal| match nal[0] & 0x1f {
        7 => {
            if sps.as_slice() != nal {
                sps.clear();
                sps.extend_from_slice(nal);
            }
        }
        8 => {
            if pps.as_slice() != nal {
                pps.clear();
                pps.extend_from_slice(nal);
            }
        }
        9 => {} // access unit delimiter: not necessary in MP4
        t => {
            if t == 5 {
                key = true;
            }
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
    });
    key
}

/// One box: its length, its name and what `f` writes. Only the two small calls are in the program for each box.
#[inline(always)]
pub fn bx(out: &mut Vec<u8>, name: &[u8; 4], f: impl FnOnce(&mut Vec<u8>)) {
    let s = open_box(out, name);
    f(out);
    close_box(out, s);
}

#[inline(never)]
fn open_box(out: &mut Vec<u8>, name: &[u8; 4]) -> usize {
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(name);
    out.len() - 8
}

#[inline(never)]
fn close_box(out: &mut Vec<u8>, s: usize) {
    let n = (out.len() - s) as u32;
    out[s..s + 4].copy_from_slice(&n.to_be_bytes());
}

pub fn u16b(o: &mut Vec<u8>, v: u16) {
    o.extend_from_slice(&v.to_be_bytes());
}
pub fn u32b(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_be_bytes());
}
pub fn zeros(o: &mut Vec<u8>, n: usize) {
    o.resize(o.len() + n, 0);
}

/// The picture as it is: not turned, not moved.
pub const MATRIX: [u8; 36] = *b"\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x40\0\0\0";

/// The first box of a file.
pub const FTYP: &[u8] = b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2avc1mp41";
/// The boxes `vmhd` and `smhd`.
pub const PICTURE: &[u8] = b"\0\0\0\x14vmhd\0\0\0\x01\0\0\0\0\0\0\0\0";
pub const SOUND: &[u8] = b"\0\0\0\x10smhd\0\0\0\0\0\0\0\0";

pub struct VideoInfo<'a> {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub sps: &'a [u8],
    pub pps: &'a [u8],
    /// A second picture parameter set, for the repeat frames (see h264.rs). For HEVC the video parameter set.
    pub pps2: Option<&'a [u8]>,
}

/// AAC-LC, 48 kHz, stereo. One frame has 1024 samples.
pub struct AudioInfo {
    pub frames: Vec<Arc<[u8]>>,
    /// Silence before the first audio sample, in ms.
    pub lead_ms: u32,
    pub bitrate: u32,
    pub name: &'static str,
}

const A_RATE: u32 = 48000;
const A_FRAME: u32 = 1024;
/// AAC frames in one chunk (about 0.5 s).
const A_CHUNK: usize = 24;

/// A run of samples of one track that lie together in the file. `offset` counts from the start of the data.
struct Chunk {
    /// 0 = video, then the sound tracks.
    track: usize,
    first: usize,
    count: usize,
    offset: u64,
}

/// Video and audio alternate in the file, in parts of about 0.5 s.
fn layout(vframes: &[Frame], audio: &[AudioInfo], fps: u32) -> Vec<Chunk> {
    let v_chunk = (fps as usize / 2).max(1);
    let mut chunks = Vec::new();
    let mut next = vec![0usize; audio.len() + 1];
    let mut offset = 0;
    loop {
        // The track that is the furthest behind comes next.
        let time = |t: usize| -> Option<u64> {
            if t == 0 {
                return vframes.get(next[0]).map(|f| (f.index - vframes[0].index) * 1000 / fps as u64);
            }
            (next[t] < audio[t - 1].frames.len()).then(|| next[t] as u64 * A_FRAME as u64 * 1000 / A_RATE as u64)
        };
        let Some(track) = (0..next.len()).filter(|t| time(*t).is_some()).min_by_key(|t| time(*t)) else { return chunks };
        let first = next[track];
        let (count, bytes) = if track == 0 {
            let f = &vframes[first..vframes.len().min(first + v_chunk)];
            (f.len(), f.iter().map(|f| f.data.len() as u64).sum::<u64>())
        } else {
            let all = &audio[track - 1].frames;
            let f = &all[first..all.len().min(first + A_CHUNK)];
            (f.len(), f.iter().map(|f| f.len() as u64).sum::<u64>())
        };
        chunks.push(Chunk { track, first, count, offset });
        offset += bytes;
        next[track] += count;
    }
}

/// Where the samples of one track are in the file.
#[derive(Default, Clone)]
pub struct Track {
    pub sizes: Vec<u32>,
    /// Samples that lie together: the place in the file, and how many.
    pub runs: Vec<(u64, u32)>,
}

impl Track {
    /// The tables that tell the player where each sample is. `long` = places with 64 bits in any case.
    pub fn tables(&self, m: &mut Vec<u8>, long: bool) {
        bx(m, b"stsc", |m| {
            let mut v: Vec<(u32, u32)> = vec![];
            for (i, r) in self.runs.iter().enumerate() {
                if v.last().map_or(true, |l| l.1 != r.1) {
                    v.push((i as u32 + 1, r.1));
                }
            }
            u32b(m, 0);
            u32b(m, v.len() as u32);
            for (first, n) in v {
                u32b(m, first);
                u32b(m, n);
                u32b(m, 1);
            }
        });
        bx(m, b"stsz", |m| {
            zeros(m, 8);
            u32b(m, self.sizes.len() as u32);
            self.sizes.iter().for_each(|s| u32b(m, *s));
        });
        let long = long || self.runs.iter().any(|r| r.0 > u32::MAX as u64);
        bx(m, if long { b"co64" } else { b"stco" }, |m| {
            u32b(m, 0);
            u32b(m, self.runs.len() as u32);
            for r in &self.runs {
                if long {
                    m.extend_from_slice(&r.0.to_be_bytes());
                } else {
                    u32b(m, r.0 as u32);
                }
            }
        });
    }
}

/// Count equal values one after the other: `r` has (count, value).
pub fn add_run(r: &mut Vec<(u32, u32)>, x: u32) {
    match r.last_mut() {
        Some(l) if l.1 == x => l.0 += 1,
        _ => r.push((1, x)),
    }
}

/// A table of `add_run`.
fn table(m: &mut Vec<u8>, name: &[u8; 4], version: u32, r: &[(u32, u32)]) {
    bx(m, name, |m| {
        u32b(m, version << 24);
        u32b(m, r.len() as u32);
        for (n, x) in r {
            u32b(m, *n);
            u32b(m, *x);
        }
    });
}

/// `scale` units are one second. `len` is the length of the movie, `next` a free track number.
fn mvhd(m: &mut Vec<u8>, scale: u32, len: u32, next: u32) {
    bx(m, b"mvhd", |m| {
        zeros(m, 12);
        u32b(m, scale);
        u32b(m, len);
        m.extend_from_slice(&[0, 1, 0, 0, 1, 0]); // rate 1.0, volume 1.0
        zeros(m, 10);
        m.extend_from_slice(&MATRIX);
        zeros(m, 24);
        u32b(m, next);
    });
}

/// The edit list tells the player the exact start of the sound: silence for `gap`, then `play` from the place `from`.
fn edts(m: &mut Vec<u8>, gap: u32, play: u32, from: u32) {
    bx(m, b"edts", |m| {
        bx(m, b"elst", |m| {
            u32b(m, 0);
            u32b(m, 1 + (gap > 0) as u32);
            if gap > 0 {
                u32b(m, gap);
                u32b(m, u32::MAX);
                u32b(m, 0x10000);
            }
            u32b(m, play);
            u32b(m, from);
            u32b(m, 0x10000);
        });
    });
}

/// The end of the box `tkhd`: matrix and size.
pub fn place(w: u32, h: u32) -> [u8; 44] {
    let mut p = [0; 44];
    p[..36].copy_from_slice(&MATRIX);
    p[36..38].copy_from_slice(&(w as u16).to_be_bytes());
    p[40..42].copy_from_slice(&(h as u16).to_be_bytes());
    p
}

/// One track of the index.
pub struct Trak<'a> {
    /// Players play only the tracks that are on.
    pub on: bool,
    /// Its number, from 1.
    pub id: u32,
    /// Its length in the movie.
    pub len: u32,
    /// Only sound has it, see `edts`.
    pub edit: Option<(u32, u32, u32)>,
    pub place: &'a [u8],
    /// The time scale, and the length in it.
    pub scale: u32,
    pub total: u32,
    /// Complete boxes.
    pub hdlr: &'a [u8],
    pub head: &'a [u8],
    pub stsd: &'a [u8],
    /// The length of the samples, see `add_run`.
    pub lengths: &'a [(u32, u32)],
    /// Display time minus decode time, the same way.
    pub shifts: &'a [(u32, u32)],
    /// The numbers of the keyframes, from 1. None: each sample is one.
    pub keys: Option<&'a [u32]>,
    pub data: &'a Track,
}

/// The index of a file. `scale` units are one second, and `len` is the length of the movie.
/// `long` = places with 64 bits in any case.
pub fn index(scale: u32, len: u32, tracks: &[Trak], long: bool) -> Vec<u8> {
    let mut m = vec![];
    bx(&mut m, b"moov", |m| {
        mvhd(m, scale, len, tracks.len() as u32 + 1);
        for t in tracks {
            bx(m, b"trak", |m| {
                bx(m, b"tkhd", |m| {
                    u32b(m, if t.on { 3 } else { 2 });
                    zeros(m, 8);
                    u32b(m, t.id);
                    u32b(m, 0);
                    u32b(m, t.len);
                    zeros(m, 10);
                    // Tracks of one group replace each other. Sound has the volume 1.0.
                    m.extend_from_slice(if t.edit.is_some() { &[0, 1, 1, 0, 0, 0] } else { &[0; 6] });
                    m.extend_from_slice(t.place);
                });
                if let Some((gap, play, from)) = t.edit {
                    edts(m, gap, play, from);
                }
                bx(m, b"mdia", |m| {
                    bx(m, b"mdhd", |m| {
                        zeros(m, 12);
                        u32b(m, t.scale);
                        u32b(m, t.total);
                        u32b(m, 0x55c4_0000); // language: undetermined
                    });
                    m.extend_from_slice(t.hdlr);
                    bx(m, b"minf", |m| {
                        m.extend_from_slice(t.head);
                        // The data is in the same file.
                        m.extend_from_slice(b"\0\0\0\x24dinf\0\0\0\x1cdref\0\0\0\0\0\0\0\x01\0\0\0\x0curl \0\0\0\x01");
                        bx(m, b"stbl", |m| {
                            m.extend_from_slice(t.stsd);
                            table(m, b"stts", 0, t.lengths);
                            if t.shifts.iter().any(|x| x.1 != 0) {
                                table(m, b"ctts", t.shifts.iter().any(|x| (x.1 as i32) < 0) as u32, t.shifts);
                            }
                            if let Some(keys) = t.keys {
                                bx(m, b"stss", |m| {
                                    u32b(m, 0);
                                    u32b(m, keys.len() as u32);
                                    keys.iter().for_each(|k| u32b(m, *k));
                                });
                            }
                            t.data.tables(m, long);
                        });
                    });
                });
            });
        }
    });
    m
}

/// The box that tells what is in a track, `vide` or `soun`.
pub fn hdlr(kind: &[u8; 4], name: &str) -> Vec<u8> {
    let mut m = vec![];
    bx(&mut m, b"hdlr", |m| {
        zeros(m, 8);
        m.extend_from_slice(kind);
        zeros(m, 12);
        m.extend_from_slice(name.as_bytes());
        m.push(0);
    });
    m
}

/// The box with the format of a track: its name, the fixed part, and the box with the parameters of the decoder.
fn stsd(name: &[u8; 4], fixed: &[u8], config: &[u8; 4], f: &mut dyn FnMut(&mut Vec<u8>)) -> Vec<u8> {
    let mut m = vec![];
    bx(&mut m, b"stsd", |m| {
        m.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        bx(m, name, |m| {
            m.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]); // data reference index
            m.extend_from_slice(fixed);
            bx(m, config, f);
        });
    });
    m
}

/// The format of a picture track: H.264, or another one that looks the same.
pub fn picture(name: &[u8; 4], w: u32, h: u32, config: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut b = [0; 70];
    b[16..18].copy_from_slice(&(w as u16).to_be_bytes());
    b[18..20].copy_from_slice(&(h as u16).to_be_bytes());
    (b[21], b[25]) = (72, 72); // dpi
    b[33] = 1; // frames per sample
    b[66..].copy_from_slice(&[0, 24, 255, 255]);
    stsd(name, &b, config, &mut |m| m.extend_from_slice(data))
}

/// The format of an AAC track. `data` = the parameters of the decoder.
pub fn aac(rate: u32, channels: u8, bitrate: u32, data: &[u8]) -> Vec<u8> {
    let mut b = [0; 20];
    (b[9], b[11]) = (channels, 16);
    b[16..18].copy_from_slice(&(rate as u16).to_be_bytes());
    let n = data.len() as u8;
    stsd(b"mp4a", &b, b"esds", &mut |m| {
        // ES descriptor. In it: AAC, audio stream.
        m.extend_from_slice(&[0, 0, 0, 0, 3, 23 + n, 0, 0, 0, 4, 15 + n, 0x40, 0x15, 0, 0, 0]);
        u32b(m, bitrate);
        u32b(m, bitrate);
        m.extend_from_slice(&[5, n]);
        m.extend_from_slice(data);
        m.extend_from_slice(&[6, 1, 2]);
    })
}

/// The format of the sound of OpenClip: AAC-LC, 48 kHz, stereo.
pub fn mp4a(bitrate: u32) -> Vec<u8> {
    aac(A_RATE, 2, bitrate, &[0x11, 0x90])
}

/// The format of the picture of OpenClip, when it is H.264.
fn avc1(v: &VideoInfo) -> Vec<u8> {
    fn put(m: &mut Vec<u8>, p: &[u8]) {
        u16b(m, p.len() as u16);
        m.extend_from_slice(p);
    }
    let mut m = vec![1, v.sps[1], v.sps[2], v.sps[3], 0xff, 0xe1]; // 4-byte NAL lengths, 1 SPS
    put(&mut m, v.sps);
    m.push(1 + v.pps2.is_some() as u8);
    put(&mut m, v.pps);
    if let Some(p) = v.pps2 {
        put(&mut m, p);
    }
    picture(b"avc1", v.width, v.height, b"avcC", &m)
}

/// One sound track of the index.
pub struct Sound {
    pub track: Track,
    /// Silence before the first sample, in ms.
    pub lead: u32,
    pub bitrate: u32,
    pub name: &'static str,
}

/// The index of a clip or a recording. `lengths` is how long the pictures stay, in frames: (count, length).
/// `keys` has the numbers of the keyframes, from 1.
pub fn moov(v: &VideoInfo, video: &Track, lengths: &[(u32, u32)], keys: &[u32], sound: &[Sound], long: bool) -> Vec<u8> {
    let span: u64 = lengths.iter().map(|l| l.0 as u64 * l.1 as u64).sum();
    let ms = (span * 1000 / v.fps as u64) as u32;
    // A very long recording needs larger units.
    let unit = if span * 1000 > u32::MAX as u64 { 1 } else { 1000 };
    let format = crate::codec::entry(v.width, v.height, v.sps, v.pps, v.pps2.unwrap_or(&[])).unwrap_or_else(|| avc1(v));
    let (kind, size) = (hdlr(b"vide", "OpenClip"), place(v.width, v.height));
    // With no missing frame this is one entry: constant frame rate.
    let lengths: Vec<_> = lengths.iter().map(|l| (l.0, l.1.wrapping_mul(unit))).collect();
    let mut list = vec![Trak { on: true, id: 1, len: ms, edit: None, place: &size, scale: v.fps * unit, total: (span as u32).wrapping_mul(unit), hdlr: &kind, head: PICTURE, stsd: &format, lengths: &lengths, shifts: &[], keys: Some(keys), data: video }];
    let boxes: Vec<_> = sound.iter().map(|s| (hdlr(b"soun", s.name), mp4a(s.bitrate), [(s.track.sizes.len() as u32, A_FRAME)])).collect();
    let none = place(0, 0);
    // The mix is the first one in `sound`, but the last one in the file. Windows plays the last track, whatever
    // the flags say. Browsers, Discord and ffmpeg look at the flags. So all of them play the mix.
    for i in 1..=sound.len() {
        let i = i % sound.len();
        let (s, b) = (&sound[i], &boxes[i]);
        let count = b.2[0].0;
        let play = ((count as u64 * A_FRAME as u64 * 1000 / A_RATE as u64) as u32).min(ms.saturating_sub(s.lead));
        // Only the picture and the mix are on: players must not play the parts too.
        list.push(Trak { on: i == 0, id: i as u32 + 2, len: s.lead + play, edit: Some((s.lead, play, 0)), place: &none, scale: A_RATE, total: count.wrapping_mul(A_FRAME), hdlr: &b.0, head: SOUND, stsd: &b.1, lengths: &b.2, shifts: &[], keys: None, data: &s.track });
    }
    index(1000, ms, &list, long)
}

/// All that is in the file before the data, and the length of the data.
pub fn header(v: &VideoInfo, frames: &[Frame], audio: &[AudioInfo]) -> (Vec<u8>, u64) {
    let data_len: u64 =
        frames.iter().map(|f| f.data.len() as u64).sum::<u64>() + audio.iter().flat_map(|a| &a.frames).map(|f| f.len() as u64).sum::<u64>();
    // From 4 GB on, the places in the file need 64 bits.
    let long = data_len > 0xf000_0000;
    let mut tracks = vec![Track::default(); audio.len() + 1];
    tracks[0].sizes = frames.iter().map(|f| f.data.len() as u32).collect();
    for (t, a) in tracks[1..].iter_mut().zip(audio) {
        t.sizes = a.frames.iter().map(|f| f.len() as u32).collect();
    }
    for c in layout(frames, audio, v.fps) {
        tracks[c.track].runs.push((c.offset, c.count as u32));
    }
    let mut video = tracks.remove(0);
    let mut sound: Vec<_> = tracks.into_iter().zip(audio).map(|(track, a)| Sound { track, lead: a.lead_ms, bitrate: a.bitrate, name: a.name }).collect();
    // Frame numbers follow the real clock. A missing number means the frame before it stays longer.
    let mut lengths = vec![];
    for (i, f) in frames.iter().enumerate() {
        add_run(&mut lengths, frames.get(i + 1).map_or(1, |n| n.index - f.index) as u32);
    }
    let keys: Vec<u32> = (1..).zip(frames).filter(|(_, f)| f.key).map(|(i, _)| i).collect();
    let mut head = FTYP.to_vec();
    // The index size does not depend on the offsets. Build it one time to learn its size.
    let start = (head.len() + moov(v, &video, &lengths, &keys, &sound, long).len() + if long { 16 } else { 8 }) as u64;
    for t in std::iter::once(&mut video).chain(sound.iter_mut().map(|s| &mut s.track)) {
        t.runs.iter_mut().for_each(|r| r.0 += start);
    }
    head.extend(moov(v, &video, &lengths, &keys, &sound, long));
    mdat(&mut head, data_len, long);
    (head, data_len)
}

/// The start of the box with the data.
pub fn mdat(m: &mut Vec<u8>, len: u64, long: bool) {
    u32b(m, if long { 1 } else { len as u32 + 8 });
    m.extend_from_slice(b"mdat");
    if long {
        m.extend_from_slice(&(len + 16).to_be_bytes());
    }
}

/// Write a clip. `frames` must start with a keyframe.
pub fn write(path: &Path, v: &VideoInfo, frames: &[Frame], audio: &[AudioInfo]) -> io::Result<(u64, std::path::PathBuf)> {
    if frames.is_empty() || !crate::codec::ready(v.sps, v.pps) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no video data"));
    }
    let (head, data_len) = header(v, frames, audio);
    // Write to a temporary name first. A crash leaves no broken .mp4 file. Two saves can run at the same moment,
    // so each one has its own name.
    static NR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let tmp = path.with_file_name(format!("openclip-{}-{}.mp4.part", std::process::id(), NR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    if let Err(e) = write_data(&tmp, &head, v, frames, audio) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // The clip is complete now. An error with the name must not delete it.
    Ok((head.len() as u64 + data_len, settle_well(&tmp, path)?))
}

fn write_data(tmp: &Path, head: &[u8], v: &VideoInfo, frames: &[Frame], audio: &[AudioInfo]) -> io::Result<()> {
    let mut f = io::BufWriter::with_capacity(1 << 20, File::create(tmp)?);
    f.write_all(head)?;
    for c in layout(frames, audio, v.fps) {
        if c.track > 0 {
            for a in &audio[c.track - 1].frames[c.first..c.first + c.count] {
                f.write_all(a)?;
            }
        } else {
            for fr in &frames[c.first..c.first + c.count] {
                f.write_all(&fr.data.read()?)?;
            }
        }
    }
    f.flush()?;
    // After a power cut the name must not be there without the data.
    f.get_ref().sync_all()
}

/// The same as `settle`, but it does not give up at once.
pub fn settle_well(from: &Path, to: &Path) -> io::Result<std::path::PathBuf> {
    // A virus scanner can hold the file for a moment.
    for _ in 0..20 {
        if let Ok(p) = settle(from, to) {
            return Ok(p);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // Windows does not take that name or that folder. The file is complete, so it gets a plain name.
    let name = from.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    settle(from, &from.with_file_name(format!("{}.mp4", name.trim_end_matches(".mp4"))))
}

/// Give a complete file its name. It never replaces a file: a clip and a recording can get the same name at the
/// same moment. Then the second one gets a number.
pub fn settle(from: &Path, to: &Path) -> io::Result<std::path::PathBuf> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS};
    use crate::app::wide_path as wide;
    let (a, stem) = (wide(from), to.file_stem().unwrap_or_default().to_string_lossy().into_owned());
    let mut at = to.to_path_buf();
    for i in 2.. {
        let b = wide(&at);
        match unsafe { MoveFileExW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr()), MOVE_FILE_FLAGS(0)) } {
            Ok(()) => return Ok(at),
            Err(_) if at.exists() && i < 1000 => at = to.with_file_name(format!("{stem} {i}.mp4")),
            Err(e) => return Err(io::Error::from_raw_os_error(e.code().0 & 0xffff)),
        }
    }
    unreachable!()
}

#[cfg(test)]
mod start_code_tests {
    use super::*;

    /// The version before, that looked at each byte.
    fn old(src: &[u8], out: &mut Vec<u8>, sps: &mut Vec<u8>, pps: &mut Vec<u8>) -> bool {
        let mut key = false;
        let mut i = 0;
        let n = src.len();
        // Find the first start code.
        let mut start = None;
        while i + 3 <= n {
            if src[i] == 0 && src[i + 1] == 0 && src[i + 2] == 1 {
                start = Some(i + 3);
                i += 3;
                break;
            }
            i += 1;
        }
        while let Some(s) = start {
            // Find the next start code, or the end.
            let mut end = n;
            let mut next = None;
            while i + 3 <= n {
                if src[i] == 0 && src[i + 1] == 0 && src[i + 2] == 1 {
                    end = i;
                    next = Some(i + 3);
                    i += 3;
                    break;
                }
                i += 1;
            }
            // Zero bytes before a start code are not part of the NAL unit.
            while end > s && src[end - 1] == 0 {
                end -= 1;
            }
            let nal = &src[s..end];
            if !nal.is_empty() {
                match nal[0] & 0x1f {
                    7 => {
                        if sps.as_slice() != nal {
                            sps.clear();
                            sps.extend_from_slice(nal);
                        }
                    }
                    8 => {
                        if pps.as_slice() != nal {
                            pps.clear();
                            pps.extend_from_slice(nal);
                        }
                    }
                    9 => {} // access unit delimiter: not necessary in MP4
                    t => {
                        if t == 5 {
                            key = true;
                        }
                        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        out.extend_from_slice(nal);
                    }
                }
            }
            start = next;
        }
        key
    }

    fn noise(n: usize, small: bool, seed: &mut u32) -> Vec<u8> {
        (0..n).map(|_| {
            *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = (*seed >> 23) as u8;
            // Many 0 and 1, so start codes come in all positions.
            if small { v % 3 } else { v }
        }).collect()
    }

    #[test]
    fn same_as_each_byte() {
        let mut seed = 3;
        let mut found = 0;
        for i in 0..200_000 {
            let v = noise(i % 40, true, &mut seed);
            let (mut a, mut b) = ((vec![], vec![], vec![]), (vec![], vec![], vec![]));
            let k = (old(&v, &mut a.0, &mut a.1, &mut a.2), annexb_to_avcc(&v, &mut b.0, &mut b.1, &mut b.2));
            assert!(a == b && k.0 == k.1, "{v:?}");
            found += !a.0.is_empty() as u32;
        }
        println!("{found} of 200000 had a start code");
        assert!(found > 10_000);
    }

    /// Measurement: a frame of 25 KB, as in full motion at 12 Mbit/s and 60 fps.
    #[test]
    fn start_code_speed() {
        let cyc = || unsafe {
            let mut c = 0u64;
            crate::recorder::QueryThreadCycleTime(windows::Win32::System::Threading::GetCurrentThread(), &mut c);
            c
        };
        let mut seed = 3;
        let mut v = vec![0, 0, 0, 1, 0x41];
        // An encoder never makes 0 0 0 to 0 0 3 inside a frame.
        v.extend(noise(25_000, false, &mut seed).iter().map(|x| (*x).max(1)));
        for (name, f) in [("each byte", old as fn(&[u8], &mut Vec<u8>, &mut Vec<u8>, &mut Vec<u8>) -> bool), ("each third", annexb_to_avcc)].repeat(2) {
            let (mut out, mut a, mut b) = (vec![], vec![], vec![]);
            let c = cyc();
            for _ in 0..2000 {
                out.clear();
                f(std::hint::black_box(&v), &mut out, &mut a, &mut b);
            }
            println!("{name}: {:.1} thousand cycles per frame of 25 KB", (cyc() - c) as f64 / 2e6);
        }
    }
}
