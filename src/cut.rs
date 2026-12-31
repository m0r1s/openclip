//! Cut an MP4 file without a new encode of the picture.
//!
//! The data of each frame goes to the new file byte for byte, together with the original codec header.
//! Only the pictures before the first keyframe of the cut are new, see below.
//! The MP4 writer of Windows does not do that: it removes the parameter sets inside the H.264 data.
//! Clips of some other recorders have parameter sets there that are different from the header.
//! Without them the picture is black.
//!
//! A cut can start between two keyframes. The decoder needs the keyframe before it, but the user cut these
//! pictures away and may not want to give them to others. So the pictures from the cut to the next keyframe are
//! encoded again, and the old data starts at that keyframe (`Track::clean_start`). This works with H.264.
//!
//! For other formats, the data starts at the keyframe before the cut. These early frames
//! last one tick each, together less than 3 ms, so the clip starts exactly at the cut in all players.
//! An edit list would be the usual way, but the Windows player reads it wrongly for the picture:
//! it shows the pictures later, not earlier. So the picture never gets one. Files with B frames have
//! negative display offsets instead, which all players read correctly.

use crate::aac::Aac;
use crate::audio::{FRAME, OLD_NAMES, PARTS, RATE};
use crate::mp4::{self, add_run, u32b, Trak};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

fn bad(t: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, t.to_string())
}

/// The error for all that is wrong in a file. Nobody reads a longer text: `make_cut` then tries another way.
fn damaged() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

#[derive(Clone, Copy)]
struct Sample {
    /// Place in the old file. With the bit `OWN`: place in `Track::own`.
    at: u64,
    size: u32,
    /// Decode time and length, in the time scale of the track.
    dts: u64,
    len: u32,
    /// Display time minus decode time.
    shift: i32,
    key: bool,
    /// `Track::sets` comes before the data. `size` counts it too.
    sets: bool,
}

const OWN: u64 = 1 << 63;

#[derive(Clone)]
struct Track {
    video: bool,
    /// The number of a separate sound that is also in the mix. Players must not play it.
    part: Option<usize>,
    name: String,
    /// Do players play it?
    on: bool,
    scale: u32,
    /// The matrix and the size, see `mp4::place`.
    place: [u8; 44],
    /// Complete boxes, taken over without a change.
    hdlr: Vec<u8>,
    head: Vec<u8>,
    stsd: Vec<u8>,
    samples: Vec<Sample>,
    /// The place in the track that is second 0 of the clip. In the time scale of the track.
    zero: i64,
    /// New data, see `OWN`.
    own: Vec<u8>,
    /// The parameter sets for keyframes after a part with other ones.
    sets: Vec<u8>,
}

/// Display time of a sample.
fn shown(s: &Sample) -> i64 {
    s.dts as i64 + s.shift as i64
}

/// The display times in order.
#[inline(never)]
fn times(s: &[Sample]) -> Vec<i64> {
    let mut v: Vec<i64> = s.iter().map(shown).collect();
    crate::order::sort(&mut v, |a, b| a < b);
    v
}

/// Read `n` bytes from the place `at` to the end of `v`.
#[inline(never)]
fn load(f: &mut File, at: u64, n: u64, v: &mut Vec<u8>) -> io::Result<()> {
    let k = v.len();
    v.resize(k + n as usize, 0);
    f.seek(SeekFrom::Start(at))?;
    f.read_exact(&mut v[k..])
}

/// Only the tracks for which this is true stay.
#[inline(never)]
fn only(t: &mut Vec<Track>, f: &mut dyn FnMut(&Track) -> bool) {
    t.retain(|t| f(t));
}

#[inline(never)]
fn be32(d: &[u8], i: usize) -> Option<u32> {
    d.get(i..i + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()))
}

fn be64(d: &[u8], i: usize) -> Option<u64> {
    Some((be32(d, i)? as u64) << 32 | be32(d, i + 4)? as u64)
}

/// Take the first box from `d`: name, complete box, content.
#[inline(never)]
fn next_box<'a>(d: &mut &'a [u8]) -> Option<([u8; 4], &'a [u8], &'a [u8])> {
    let (mut n, mut h) = (be32(d, 0)? as usize, 8);
    let name = be32(d, 4)?.to_be_bytes();
    if n == 1 && d.len() >= 16 {
        (n, h) = (be64(d, 8)? as usize, 16);
    } else if n == 0 {
        n = d.len();
    }
    let all = d.get(..n)?;
    let inside = all.get(h..)?;
    *d = &d[n..];
    Some((name, all, inside))
}

/// The first box with this name in `d`: complete box, content.
fn find<'a>(mut d: &'a [u8], name: &[u8; 4]) -> Option<(&'a [u8], &'a [u8])> {
    while let Some(b) = next_box(&mut d) {
        if b.0 == *name {
            return Some((b.1, b.2));
        }
    }
    None
}

fn need<'a>(d: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    find(d, name).map(|b| b.1)
}

/// The time scale in the box `name`. The first byte of a box tells how long its numbers are.
fn scale(d: &[u8], name: &[u8; 4]) -> Option<u32> {
    let b = need(d, name)?;
    be32(b, if *b.first()? == 1 { 20 } else { 12 }).map(|x| x.max(1))
}

// ---------------------------------------------------------------- mkv

fn uint(v: &[u8]) -> u64 {
    v.iter().fold(0, |a, b| a << 8 | *b as u64)
}

/// The element of an mkv file at the start of `d`: id, start of the content, length.
#[inline(never)]
fn element(d: &[u8]) -> Option<(u32, usize, u64)> {
    // The zeros at the start of a number tell how many bytes it has.
    let number = |i: usize| {
        let n = d.get(i)?.leading_zeros() as usize + 1;
        d.get(i..i + n).filter(|_| n < 9).map(|b| (uint(b), n))
    };
    let (id, a) = number(0)?;
    let (len, b) = number(a)?;
    let most = (1 << (7 * b)) - 1;
    // All ones: the length is not known. The element goes to the end.
    Some((id as u32, a + b, if len & most == most { u64::MAX } else { len & most }))
}

/// Take the first element from a small part that is in memory: id and content.
fn next_element<'a>(d: &mut &'a [u8]) -> Option<(u32, &'a [u8])> {
    let (id, from, n) = element(d)?;
    let (x, rest) = d[from..].split_at(n.min((d.len() - from) as u64) as usize);
    *d = rest;
    Some((id, x))
}

/// The content of the first element with this id in `d`.
fn sub(mut d: &[u8], id: u32) -> Option<&[u8]> {
    while let Some(e) = next_element(&mut d) {
        if e.0 == id {
            return Some(e.1);
        }
    }
    None
}

/// The file in pieces of 64 KB: most elements are small.
struct Window<'a> {
    f: &'a mut File,
    end: u64,
    at: u64,
    d: Vec<u8>,
}

impl Window<'_> {
    /// `n` bytes from the place `at`, or less at the end of the file.
    fn get(&mut self, at: u64, n: u64) -> Option<&[u8]> {
        if at < self.at || at + n > self.at + self.d.len() as u64 {
            self.d.clear();
            self.at = at;
            load(self.f, at, n.max(1 << 16).min(self.end.saturating_sub(at)), &mut self.d).ok()?;
        }
        let d = &self.d[(at - self.at) as usize..];
        Some(&d[..d.len().min(n as usize)])
    }
    /// One element: id, start of the content, length.
    fn element(&mut self, at: u64, end: u64) -> Option<(u32, u64, u64)> {
        let (id, a, n) = element(self.get(at, 16)?)?;
        let from = at + a as u64;
        Some((id, from, n.min(end.saturating_sub(from))))
    }
}

/// The tracks of an mkv file, as if they came from an mp4 file.
fn mkv(f: &mut File, end: u64) -> Option<Vec<Track>> {
    let mut w = Window { f, end, at: 0, d: vec![] };
    let (_, a, n) = w.element(0, end)?;
    let (id, mut at, n) = w.element(a + n, end)?;
    if id != 0x18538067 {
        return None;
    }
    let mut unit = 1_000_000u64;
    // The tracks and their numbers. `last` had the last block.
    let (mut list, mut numbers, mut last): (Vec<Track>, _, _) = (vec![], vec![], 0);
    let mut cluster = 0u64;
    let stop = at + n;
    while at + 2 < stop {
        let Some((id, from, n)) = w.element(at, stop) else { break };
        at = from + n;
        match id {
            // Information, cluster, group: go into them.
            0x1549A966 | 0x1F43B675 | 0xA0 => at = from,
            0x2AD7B1 => unit = uint(w.get(from, n.min(8))?).max(1),
            0xE7 => cluster = uint(w.get(from, n.min(8))?),
            0x1654AE6B => {
                let mut d = w.get(from, n.min(1 << 20))?;
                while let Some((id, t)) = next_element(&mut d) {
                    if id == 0xAE {
                        numbers.extend(mkv_track(t, &mut list));
                    }
                }
            }
            0xA3 | 0xA1 => {
                let h = w.get(from, n.min(8))?;
                let k = h.first().map_or(8, |x| x.leading_zeros() as usize + 1);
                if h.len() < k + 3 {
                    break;
                }
                let nr = uint(&h[..k]) & !(1 << (7 * k));
                let time = cluster as i64 + i16::from_be_bytes([h[k], h[k + 1]]) as i64;
                if let Some(i) = numbers.iter().position(|x| *x == nr) {
                    let t = &mut list[i];
                    // Several frames in one block: not possible here.
                    if h[k + 2] & 0x06 != 0 && !t.foreign() {
                        return None;
                    }
                    let head = k as u64 + 3;
                    // A block in a group is a keyframe when it has no reference. That comes after it.
                    t.samples.push(Sample { at: from + head, size: (n - head) as u32, dts: time.max(0) as u64, len: 0, shift: 0, key: id == 0xA1 || h[k + 2] & 0x80 != 0, sets: false });
                    last = i;
                }
            }
            0xFB => {
                if let Some(s) = list.get_mut(last).and_then(|t| t.samples.last_mut()) {
                    s.key = false;
                }
            }
            _ => {}
        }
    }
    only(&mut list, &mut |t| !t.samples.is_empty());
    for t in &mut list {
        let scale = t.scale as u64;
        const SECOND: u64 = 1_000_000_000;
        for s in &mut t.samples {
            let ns = s.dts.wrapping_mul(unit);
            s.dts = (ns / SECOND).wrapping_mul(scale) + ns % SECOND * scale / SECOND;
        }
        // The times are display times. The decode times are the same times in order.
        let dts = times(&t.samples);
        if !t.video {
            t.zero = -(t.samples[0].dts as i64);
        }
        for (i, s) in t.samples.iter_mut().enumerate() {
            if t.video {
                let len = match dts.get(i + 1) {
                    Some(x) => x - dts[i],
                    None if i > 0 => dts[i] - dts[i - 1],
                    None => scale as i64 / 60,
                };
                (s.dts, s.len, s.shift) = (dts[i] as u64, len as u32, (s.dts as i64 - dts[i]) as i32);
            } else {
                // Sound has frames of 1024 samples. The times in the file are rounded.
                (s.dts, s.len, s.key) = (i as u64 * 1024, 1024, true);
            }
        }
    }
    Some(list)
}

/// Put one track into `list`. Returns its number.
fn mkv_track(d: &[u8], list: &mut Vec<Track>) -> Option<u64> {
    let nr = uint(sub(d, 0xD7)?);
    let data = sub(d, 0x63A2).unwrap_or(&[]);
    let codec = sub(d, 0x86)?;
    let sound = sub(d, 0x83) == Some(&[2]);
    let (mut place, mut scale) = (mp4::place(0, 0), 90000);
    let stsd = if sound || codec == b"A_AAC" {
        let e = sub(d, 0xE1).unwrap_or(&[]);
        let rate = match sub(e, 0xB5) {
            Some(v) if v.len() == 8 => f64::from_be_bytes(v.try_into().unwrap()),
            Some(v) if v.len() == 4 => f32::from_be_bytes(v.try_into().unwrap()) as f64,
            _ => 8000.0,
        };
        scale = rate as u32;
        // Each other sound: a track without a header, see `Track::foreign`.
        if codec == b"A_AAC" { mp4::aac(scale, sub(e, 0x9F).map_or(1, uint) as u8, 0, data) } else { vec![] }
    } else {
        let (name, config) = match codec {
            b"V_AV1" => (b"av01", b"av1C"),
            b"V_MPEG4/ISO/AVC" => (b"avc1", b"avcC"),
            b"V_MPEGH/ISO/HEVC" => (b"hvc1", b"hvcC"),
            _ => return None,
        };
        let e = sub(d, 0xE0)?;
        let (w, h) = (uint(sub(e, 0xB0)?) as u32, uint(sub(e, 0xBA)?) as u32);
        place = mp4::place(w, h);
        mp4::picture(name, w, h, config, data)
    };
    let video = !sound && codec != b"A_AAC";
    let (kind, head) = if video { (b"vide", mp4::PICTURE) } else { (b"soun", mp4::SOUND) };
    list.push(Track { video, part: None, name: String::new(), on: true, scale: scale.max(1), place, hdlr: mp4::hdlr(kind, ""), head: head.to_vec(), stsd, samples: vec![], zero: 0, own: vec![], sets: vec![] });
    Some(nr)
}

// ---------------------------------------------------------------- mp4

/// Read the index of a file: the `ftyp` box and all sound and picture tracks.
fn index(f: &mut File) -> io::Result<(Vec<u8>, Vec<Track>)> {
    let end = f.metadata()?.len();
    let (mut at, mut ftyp, mut moov, mut h) = (0u64, vec![], vec![], vec![]);
    while at + 8 <= end {
        h.clear();
        load(f, at, 16.min(end - at), &mut h)?;
        if at == 0 && h.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            return Ok((mp4::FTYP.to_vec(), mkv(f, end).ok_or_else(damaged)?));
        }
        let n = match uint(&h[..4]) {
            0 => end - at,
            1 => be64(&h, 8).ok_or_else(damaged)?,
            n => n,
        };
        if n < 8 || n > end - at {
            break;
        }
        let to = match &h[4..8] {
            // The index is in many pieces.
            b"moof" => return Err(damaged()),
            b"ftyp" => Some(&mut ftyp),
            b"moov" => Some(&mut moov),
            _ => None,
        };
        if let Some(to) = to.filter(|_| n < 1 << 28) {
            to.clear();
            load(f, at, n, to)?;
        }
        at += n;
    }
    let mut d = need(&moov, b"moov").ok_or_else(damaged)?;
    let movie = scale(d, b"mvhd").ok_or_else(damaged)?;
    let mut v = vec![];
    while let Some(b) = next_box(&mut d) {
        if b.0 == *b"trak" {
            track(b.2, movie, end, &mut v).ok_or_else(damaged)?;
        }
    }
    // Only OpenClip has the mix with its name, and separate sounds that are off.
    let mix = v.iter().any(|t| !t.video && t.on && t.name == "OpenClip");
    let own = |t: &&mut Track| !t.video && !t.on && !t.name.is_empty() && (mix || OLD_NAMES.contains(&&t.name[..]));
    for (i, t) in v.iter_mut().filter(own).take(PARTS).enumerate() {
        t.part = Some(i);
    }
    Ok((ftyp, v))
}

fn open(src: &Path) -> io::Result<(File, Vec<u8>, Vec<Track>)> {
    let mut f = File::open(src)?;
    let (ftyp, tracks) = index(&mut f)?;
    Ok((f, ftyp, tracks))
}

/// The table `b` has (count, value): give each sample its value.
fn spread(b: &[u8], samples: &mut [Sample], f: &mut dyn FnMut(&mut Sample, u32)) -> Option<()> {
    let mut s = samples.iter_mut();
    for k in 0..be32(b, 4)? as usize {
        let (n, x) = (be32(b, 8 + 8 * k)?, be32(b, 12 + 8 * k)?);
        s.by_ref().take(n as usize).for_each(|s| f(s, x));
    }
    Some(())
}

/// Put one track into `list`, when it has sound or pictures. `size` = the length of the file. None: damaged.
fn track(t: &[u8], movie: u32, size: u64, list: &mut Vec<Track>) -> Option<()> {
    let mdia = need(t, b"mdia")?;
    let (hdlr, h) = find(mdia, b"hdlr")?;
    let video = match h.get(8..12) {
        Some(b"vide") => true,
        Some(b"soun") => false,
        _ => return Some(()),
    };
    let scale = scale(mdia, b"mdhd")?;
    let minf = need(mdia, b"minf")?;
    let head = find(minf, if video { b"vmhd" } else { b"smhd" })?.0.to_vec();
    let stbl = need(minf, b"stbl")?;
    let stsd = find(stbl, b"stsd")?.0.to_vec();
    let tkhd = need(t, b"tkhd")?;
    let m = if *tkhd.first()? == 1 { 52 } else { 40 };
    let mut place: [u8; 44] = tkhd.get(m..m + 44)?.try_into().unwrap();
    if !video {
        place[36..].fill(0);
    }

    // Sizes, then the place of each sample by its chunk.
    let z = need(stbl, b"stsz")?;
    let (same, count) = (be32(z, 4)?, be32(z, 8)? as usize);
    if count == 0 {
        return Some(());
    }
    // Sound that is not compressed has 48,000 entries in each second. A long file would need many GB of RAM.
    if count > 20_000_000 {
        return None;
    }
    // A damaged file can tell any number here. Each sample has at least one byte in the file.
    if same as u64 * count as u64 > size {
        return None;
    }
    let mut samples = Vec::with_capacity(count.min(z.len() / 4 + 1));
    for i in 0..count {
        let size = if same > 0 { same } else { be32(z, 12 + 4 * i)? };
        samples.push(Sample { at: 0, size, dts: 0, len: 0, shift: 0, key: true, sets: false });
    }
    let (co, wide) = match need(stbl, b"stco") {
        Some(b) => (b, false),
        None => (need(stbl, b"co64")?, true),
    };
    let sc = need(stbl, b"stsc")?;
    let (runs, chunks) = (be32(sc, 4)? as usize, be32(co, 4)? as usize);
    let (mut i, mut run) = (0, 0);
    for c in 0..chunks {
        while run + 1 < runs && be32(sc, 8 + 12 * (run + 1))? as usize <= c + 1 {
            run += 1;
        }
        let mut at = if wide { be64(co, 8 + 8 * c)? } else { be32(co, 8 + 4 * c)? as u64 };
        for _ in 0..be32(sc, 8 + 12 * run + 4)? {
            let Some(s) = samples.get_mut(i) else { break };
            s.at = at;
            // Not after the end of the file.
            at = at.checked_add(s.size as u64).filter(|x| *x <= size)?;
            i += 1;
        }
    }
    // Some have no place.
    if i < count {
        return None;
    }
    // Times
    let mut dts = 0u64;
    spread(need(stbl, b"stts")?, &mut samples, &mut |s, d| {
        (s.dts, s.len) = (dts, d);
        dts += d as u64;
    })?;
    if let Some(ct) = need(stbl, b"ctts") {
        spread(ct, &mut samples, &mut |s, d| s.shift = d as i32)?;
    }
    if let Some(ss) = need(stbl, b"stss") {
        samples.iter_mut().for_each(|s| s.key = false);
        for k in 0..be32(ss, 4)? as usize {
            if let Some(s) = samples.get_mut((be32(ss, 8 + 4 * k)? as usize).wrapping_sub(1)) {
                s.key = true;
            }
        }
    }
    // The edit list: empty time at the start, then the first place that is played.
    let mut zero = 0i64;
    if let Some(e) = need(t, b"edts").and_then(|b| need(b, b"elst")) {
        let long = *e.first()? == 1;
        let step = if long { 20 } else { 12 };
        for k in 0..be32(e, 4)? as usize {
            let p = 8 + step * k;
            let (len, at) = if long { (be64(e, p)?, be64(e, p + 8)? as i64) } else { (be32(e, p)? as u64, be32(e, p + 4)? as i32 as i64) };
            if at >= 0 {
                zero += at;
                break;
            }
            zero -= (len as f64 * scale as f64 / movie as f64) as i64;
        }
    }
    let name = String::from_utf8_lossy(h.get(24..).unwrap_or(&[]).split(|b| *b == 0).next().unwrap_or(&[])).into_owned();
    list.push(Track { video, part: None, name, on: tkhd.get(3)? & 1 == 1, scale, place, hdlr: hdlr.to_vec(), head, stsd, samples, zero, own: vec![], sets: vec![] });
    Some(())
}

/// The parameter sets of an H.264 track, as they are in the data: each one after its length in 4 bytes.
fn sets(stsd: &[u8]) -> Option<Vec<u8>> {
    let c = &stsd[stsd.windows(4).position(|w| w == b"avcC")? + 4..];
    // The new pictures have lengths of 4 bytes, so the old ones must have them too.
    if c.get(4)? & 3 != 3 {
        return None;
    }
    let (mut out, mut i) = (vec![], 5);
    for mask in [0x1f, 0xff] {
        let count = c.get(i)? & mask;
        i += 1;
        for _ in 0..count {
            let n = uint(c.get(i..i + 2)?) as usize;
            u32b(&mut out, n as u32);
            out.extend_from_slice(c.get(i + 2..i + 2 + n)?);
            i += 2 + n;
        }
    }
    Some(out)
}

/// Encodes the pictures between two seconds of the clip to a new file: each one, in the same size, and no others.
pub type Encode<'a> = &'a dyn Fn(f64, f64, &Path) -> io::Result<()>;

impl Track {
    /// Sound that OpenClip cannot take over as it is, for example Opus in an mkv file.
    fn foreign(&self) -> bool {
        !self.video && self.stsd.is_empty()
    }
    fn h264(&self) -> bool {
        self.stsd.get(20..24) == Some(b"avc1")
    }
    /// Display time of a sample in seconds of the clip.
    #[inline(never)]
    fn time(&self, s: &Sample) -> f64 {
        (shown(s) - self.zero) as f64 / self.scale as f64
    }
    /// How long it is, in its time scale. Only after `hide_outside`: the first sample starts at 0.
    fn length(&self) -> u64 {
        self.samples.last().map_or(0, |s| s.dts + s.len as u64)
    }
    /// Only the samples after second `a` and before second `b` stay.
    fn keep(&mut self, a: f64, b: f64) {
        let mut n = 0;
        for i in 0..self.samples.len() {
            let s = self.samples[i];
            let t = self.time(&s);
            if t > a && t < b {
                self.samples[n] = s;
                n += 1;
            }
        }
        self.samples.truncate(n);
    }

    /// Only the part from sample `first` to `last` and from second `a` to `b` stays, without the pictures before `a`.
    /// False: there are none, or it is not possible for this file. After that, and after an error, nothing is different.
    fn clean_start(&mut self, f: &mut File, (first, last): (usize, usize), a: f64, b: f64, step: &Path, encode: Encode) -> io::Result<bool> {
        let v = &self.samples[first..=last];
        let place = |t: f64| (t * self.scale as f64).round() as i64 + self.zero;
        // The same first picture as in `hide_outside`.
        let from = place(a) - v[0].len as i64 / 2;
        let all = times(v);
        if !self.h264() || self.place[..36] != mp4::MATRIX || all[0] > from {
            return Ok(false);
        }
        let old_sets = sets(&self.stsd).ok_or_else(damaged)?;
        let early = all.partition_point(|t| *t <= from);
        let start = *all.get(early).ok_or_else(damaged)?;
        // The next keyframe at which a decoder can start with other parameter sets.
        let (mut next, mut end) = (v.len(), place(b));
        let mut d = vec![];
        for (i, s) in v.iter().enumerate().filter(|(_, s)| s.key && shown(s) > start) {
            d.clear();
            load(f, s.at, s.size as u64, &mut d)?;
            let mut k = 0;
            while let Some(n) = d.get(k..k + 5).filter(|n| n[4] & 0x1f != 5) {
                k = k.saturating_add(4 + uint(&n[..4]) as usize);
            }
            if k + 5 <= d.len() {
                (next, end) = (i, shown(s));
                break;
            }
        }
        let late = all.partition_point(|t| *t < end).max(early);
        let times_ = &all[early..late];
        let sec = |t: i64| (t - self.zero) as f64 / self.scale as f64;
        encode(sec(start), sec(end), step)?;

        let (mut g, _, list) = open(step)?;
        let new = list.iter().find(|t| t.video).ok_or_else(damaged)?;
        if new.samples.len() != times_.len() || new.place[36..] != self.place[36..] {
            return Err(bad(&format!("{} new pictures, not {}", new.samples.len(), times_.len())));
        }
        let new_sets = sets(&new.stsd).ok_or_else(damaged)?;
        let order = times(&new.samples);
        let (mut own, mut out, mut dts) = (vec![], vec![], 0u64);
        for (i, s) in new.samples.iter().enumerate() {
            let at = own.len();
            if s.key {
                own.extend_from_slice(&new_sets);
            }
            load(&mut g, s.at, s.size as u64, &mut own)?;
            // Each new picture gets the time of the old one that it shows.
            let time = times_[order.binary_search(&shown(s)).unwrap_or(i)] - start;
            let len = (times_.get(i + 1).copied().unwrap_or(end) - times_[i]).max(1) as u32;
            out.push(Sample { at: at as u64 | OWN, size: (own.len() - at) as u32, dts, len, shift: (time - dts as i64) as i32, key: s.key, sets: false });
            dts += len as u64;
        }
        // Pictures after the keyframe that are shown before it need the ones that are gone. The new ones show them.
        let mut gone = 0;
        for s in &v[next..] {
            if shown(s) < end {
                gone += s.len;
                continue;
            }
            let mut n = Sample { dts, len: s.len + std::mem::take(&mut gone), shift: (shown(s) - start - dts as i64) as i32, sets: s.key, ..*s };
            if s.key {
                // A player can go from the new pictures to each of these keyframes.
                n.size += old_sets.len() as u32;
            }
            dts += n.len as u64;
            out.push(n);
        }
        (self.samples, self.own, self.sets) = (out, own, old_sets);
        self.zero -= start;
        Ok(true)
    }

    /// No clip has so many pictures in a second that they are this short.
    fn hidden(&self, s: &Sample) -> bool {
        (s.len as f64 / self.scale as f64) < 0.0005
    }

    /// Frames before second `a` and from second `b` get a length of one tick, and all others keep their place.
    fn hide_outside(&mut self, a: f64, b: f64) {
        // Fine ticks, so that many of them are still short.
        let fine = 60000u32.div_ceil(self.scale);
        self.scale *= fine;
        self.zero *= fine as i64;
        for s in &mut self.samples {
            (s.dts, s.len, s.shift) = (s.dts * fine as u64, s.len * fine, s.shift * fine as i32);
        }
        let all = times(&self.samples);
        let from = (a * self.scale as f64).round() as i64;
        let start = from + self.zero;
        // Half a frame of room: the start is on a frame, not a little after it.
        let early = all.partition_point(|t| *t <= start - self.samples[0].len as i64 / 2);
        let start = all.get(early).copied().unwrap_or(start);
        // Files with B frames: the last frames can need one that is shown after the end.
        let end = (b * self.scale as f64).round() as i64 + self.zero;
        let late = all.partition_point(|t| *t < end);
        // New decode times one after the other, and display times that keep the order.
        let mut dts = 0u64;
        for s in &mut self.samples {
            let t = shown(s);
            let i = all.partition_point(|x| *x < t);
            let mut at = (early as i64) + t - start;
            if t < start || t >= end {
                s.len = 1;
                at = if t < start { i as i64 } else { early as i64 + end - start + (i - late) as i64 };
            }
            (s.dts, s.shift) = (dts, (at - dts as i64) as i32);
            dts += s.len as u64;
        }
        self.zero = early as i64 - from;
    }

    /// Put another part of the same picture track after this one.
    fn append(&mut self, mut t: Track) {
        // The part before can end with other parameter sets, see `clean_start`.
        let s = &mut t.samples[0];
        if s.at & OWN == 0 && !s.sets && t.stsd.get(20..24) == Some(b"avc1") {
            if let Some(x) = sets(&t.stsd) {
                s.sets = true;
                s.size += x.len() as u32;
                self.sets = x;
            }
        }
        if !t.sets.is_empty() {
            self.sets = t.sets;
        }
        let room = self.own.len() as u64;
        self.own.extend_from_slice(&t.own);
        for s in &t.samples {
            let at = if s.at & OWN != 0 { s.at + room } else { s.at };
            self.samples.push(Sample { at, dts: self.length(), ..*s });
        }
    }
}

/// Louder or quieter. Loud parts go softly to the limit, they do not crackle.
pub fn louder(x: f32, gain: f32) -> f32 {
    let v = x * gain;
    let a = v.abs();
    if a <= 0.8 { v } else { v.signum() * (0.8 + 0.2 * ((a - 0.8) / 0.2).tanh()) }
}

/// The changes to the sound of a clip.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Sound {
    /// 1.0 = no change.
    pub gain: f32,
    /// The separate sounds, see `parts`. 0.0 = off, 1.0 = no change.
    pub parts: [f32; PARTS],
    /// Only the mix goes to the new file.
    pub only_mix: bool,
    pub no_video: bool,
    /// Encode the sound again with this bitrate. 0 = only when it changes.
    pub bitrate: u32,
}

impl Sound {
    pub const SAME: Sound = Sound { gain: 1.0, parts: [1.0; PARTS], only_mix: false, no_video: false, bitrate: 0 };
}

/// Compares sound tracks: which ones are also inside of another track? Many programs write a mix and its parts,
/// others write only the parts, and nothing in the file tells which.
/// The number of tracks, and for each two of them how much they have in common.
pub struct Overlap(usize, Vec<f64>);

impl Overlap {
    pub fn new(n: usize) -> Overlap {
        Overlap(n, vec![0.0; n * n])
    }
    /// The next piece of all tracks. A shorter track is silent at its end.
    pub fn add(&mut self, v: &[Vec<f32>]) {
        for (i, sum) in self.1.iter_mut().enumerate() {
            for (a, b) in v[i / v.len()].iter().zip(&v[i % v.len()]) {
                *sum += (a * b) as f64;
            }
        }
    }
    fn same(&self, i: usize, j: usize) -> f64 {
        self.1[i * self.0 + j]
    }
    fn quiet(&self, i: usize) -> bool {
        self.same(i, i) < 1e-6
    }
    /// More sound does not change the result: no track is silent, or there is a mix in the file.
    pub fn sure(&self) -> bool {
        let loud = (0..self.0).filter(|i| !self.quiet(*i)).count();
        loud == self.0 || loud > self.needed().len()
    }
    /// The tracks that together are the complete sound, each sound only once.
    pub fn needed(&self) -> Vec<usize> {
        let mut keep: Vec<usize> = (0..self.0).collect();
        // The quietest first. Of two equal tracks the first one stays.
        let order = crate::order::places(self.0, &|a, b| {
            let (x, y) = (self.same(a, a), self.same(b, b));
            x < y || (x == y && a > b)
        });
        for i in order {
            // How much of track `i` is in the other one? 1 = all of it, 0 = nothing.
            if !self.quiet(i) && keep.iter().any(|j| *j != i && self.same(i, *j) > 0.4 * self.same(i, i)) {
                keep.retain(|k| *k != i);
            }
        }
        // With a mix in the file, a silent track is one of its parts.
        if keep.len() < self.0 && keep.iter().any(|i| !self.quiet(*i)) {
            keep.retain(|i| !self.quiet(*i));
        }
        keep
    }
}

/// Add sound to a sum, which gets longer when it is too short.
#[inline(never)]
pub fn add(sum: &mut Vec<f32>, v: &[f32], level: f32) {
    sum.resize(sum.len().max(v.len()), 0.0);
    sum.iter_mut().zip(v).for_each(|(o, x)| *o += x * level);
}

/// The names of the separate sounds in the clip, and how long one picture is in seconds (0 = not known).
pub fn parts(src: &Path) -> (Vec<String>, f64) {
    let list = open(src).map_or(vec![], |x| x.2);
    let mut step = 0.0;
    let names = list.iter().filter(|t| t.part.is_some()).map(|t| if t.name == OLD_NAMES[1] { "Voice chat".into() } else { t.name.clone() }).collect();
    for t in list.iter().rev() {
        if t.video {
            // The length in the middle of all lengths.
            let mut s = t.samples.clone();
            for i in 1..s.len() {
                (s[i - 1].dts, s[i - 1].shift) = (s[i].dts.saturating_sub(s[i - 1].dts), 0);
            }
            s.pop();
            step = times(&s).get(s.len() / 2).map_or(0.0, |d| *d as f64 / t.scale as f64);
        }
    }
    (names, step)
}

/// Write one separate sound of a clip from `a` to `b` seconds to its own file. Returns the place of `a` in that file.
pub fn take_part(src: &Path, out: &Path, part: usize, a: f64, b: f64) -> io::Result<f64> {
    let (mut f, ftyp, mut tracks) = open(src)?;
    only(&mut tracks, &mut |t| t.part == Some(part));
    tracks.truncate(1);
    let t = tracks.first_mut().ok_or_else(damaged)?;
    // A little more on both sides: the decoder needs it to start clean.
    t.keep(a - 0.2, b + 0.1);
    let start = t.alone(a).ok_or_else(damaged)?;
    write(&mut f, out, &ftyp, &tracks, 0.0, b - a + start)?;
    Ok(start)
}

/// Sound for a new track: a file, the second in it where the clip starts, and how loud it is.
struct Source {
    file: PathBuf,
    start: f64,
    level: f32,
}

/// Files that are only there while a cut runs.
struct Steps(Vec<PathBuf>);

impl Drop for Steps {
    fn drop(&mut self) {
        for f in &self.0 {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// One part of the old clip in the new one, in seconds.
#[derive(Clone, Copy, Debug)]
pub struct Joint {
    /// Its start in the old clip and in the new one. Of several parts, each starts exactly at a picture.
    pub old: f64,
    pub new: f64,
    /// A keyframe near its middle, from its start. A test of the picture there is fast.
    pub test: f64,
}

/// Fade in and out where two parts meet, and at the end, in samples (5 ms). Without it the sound clicks.
const FADE: usize = 240;

/// Only the part from `a` to `b` seconds of the file stays in the picture track. Returns its start, the time of its
/// first picture, its end, and see `Joint::test`.
/// `late`: how much later the player shows the pictures.
fn picture(f: &mut File, v: &mut Track, (a, b): (f64, f64), late: f64, out: &Path, how: &Sound, encode: Encode) -> io::Result<[f64; 4]> {
    let time = |s: &Sample| v.time(s);
    // The keyframe before the start. The data starts there.
    let first = v.samples.iter().rposition(|s| s.key && time(s) <= a + 0.001).or_else(|| v.samples.iter().position(|s| s.key)).ok_or_else(damaged)?;
    let from = time(&v.samples[first]);
    let a = a.max(from);
    let last = v.samples.iter().rposition(|s| time(s) < b - 0.001).filter(|l| *l > first).ok_or_else(damaged)?;
    let s = &v.samples[first..=last];
    let long = |s: &Sample| s.len as f64 / v.scale as f64;
    let (mut end, mut real) = (0f64, f64::MAX);
    for s in s {
        let t = time(s);
        end = end.max(t + long(s));
        if t > a - long(&v.samples[first]) / 2.0 {
            real = real.min(t);
        }
    }
    let (b, real) = (end.min(b), real.max(from));
    if a >= b {
        return Err(damaged());
    }
    // Of the keyframes, the one next to the middle.
    let (mut test, mut best) = (0.0, f64::MAX);
    for t in s.iter().filter(|s| s.key).map(|s| time(s) - a) {
        let far = (t - (b - a) / 2.0).abs();
        if t >= 0.0 && far < best {
            (test, best) = (t, far);
        }
    }

    let step = Steps(vec![out.with_extension("openclip-start.part")]);
    let clean = if how.no_video { Ok(false) } else { v.clean_start(f, (first, last), a, b, &step.0[0], &|x, y, p| encode(x + late, y + late, p)) };
    if let Err(e) = &clean {
        #[cfg(test)]
        println!("no clean start: {e}");
        crate::log::note(format!("The pictures before the start of a cut stay in the file: {e}"));
    }
    let mut start = a;
    if let Ok(true) = clean {
        start = v.time(&v.samples[0]);
    } else {
        v.samples = v.samples[first..=last].to_vec();
    }
    v.hide_outside(start, b);
    Ok([a, real, b, test])
}

/// Write these parts of `src` (from and to, in seconds) one after the other to `out`.
/// `player(time)` gets the time of the first picture of the file. It returns how much later the player shows it.
/// The parts are in times of the player, so each one starts at the picture that the user sees.
/// `pcm(file, from, to)` gives a part of the complete sound of a file as 48 kHz stereo. Called only for a changed sound.
/// `encode` works with times of the player too. After an error the pictures before the start stay in the file, hidden.
pub fn cut(src: &Path, out: &Path, parts: &[(f64, f64)], how: &Sound, player: &dyn Fn(f64) -> f64, pcm: &dyn Fn(&Path, f64, f64) -> io::Result<Vec<f32>>, encode: Encode) -> io::Result<Vec<Joint>> {
    let (mut f, ftyp, mut tracks) = open(src)?;
    // Of several pictures the first one stays: Windows plays that one too.
    let mut one = false;
    only(&mut tracks, &mut |t| !t.video || !std::mem::replace(&mut one, true));
    let video = tracks.iter().position(|t| t.video).ok_or_else(damaged)?;

    let v = tracks[video].clone();
    let late = player(v.time(&v.samples[0]));
    let many = parts.len() > 1;
    let mut joints: Vec<Joint> = vec![];
    // The start of each part in the old clip, and its first sound sample in the new one. At the end the length of the new clip.
    let mut range = vec![];
    let sample = |t: f64| (t * RATE as f64).round() as usize;
    let (mut now, mut b) = (0.0, 0f64);
    for (old, end) in parts {
        let mut t = v.clone();
        let [a, real, end, test] = picture(&mut f, &mut t, (old - late, end - late), late, out, how, encode)?;
        // The pictures say how long a part is, and its sound follows them.
        let (old, test) = if many { (real + late, (test - (real - a)).max(0.0)) } else { (*old, test) };
        let (a, len) = if many { (real, t.length() as f64 / t.scale as f64) } else { (a, end - a) };
        if joints.is_empty() { tracks[video] = t } else { tracks[video].append(t) }
        joints.push(Joint { old, new: now, test });
        range.push((a, sample(now)));
        b = b.max(a + len);
        now += len;
    }
    if many {
        // Second 0 of the new clip is its first picture.
        tracks[video].zero = 0;
    }
    // From the start of the first part to the end of the last one.
    let a = range.first().ok_or_else(damaged)?.0;
    range.push((b, sample(now)));
    for t in tracks.iter_mut().filter(|t| !t.video && !t.foreign()) {
        // One more frame at the start: the decoder needs it to start clean.
        t.keep(a - 1.5 * t.samples[0].len as f64 / t.scale as f64, b);
    }
    // Sound that cannot go into the new file as it is: Windows decodes the complete sound, and it becomes one track.
    let foreign = tracks.iter().any(|t| t.foreign());
    let mut one = false;
    only(&mut tracks, &mut |t| !t.samples.is_empty() && (t.video || !foreign || !std::mem::replace(&mut one, true)));
    let mut steps = Steps(vec![]);
    let mut source = |t: &Track, level: f32| -> io::Result<Source> {
        if foreign {
            return Ok(Source { file: src.to_path_buf(), start: a + late, level });
        }
        // Windows has its own order of the tracks. A file with one track leaves no doubt.
        let mut t = t.clone();
        let start = t.alone(a).map_or(0.0, |s| (s * RATE as f64).round() / RATE as f64);
        let file = out.with_extension(format!("openclip-sound{}", steps.0.len()));
        steps.0.push(file.clone());
        write(&mut f, &file, &ftyp, &[t], 0.0, b - a + start)?;
        Ok(Source { file, start, level })
    };
    // A block of the new sound. A long recording has too much sound for the RAM.
    let total = if many { now } else { b - a };
    let read = |from: &[Source], x: f64, y: f64| -> io::Result<Vec<f32>> {
        let mut sum: Vec<f32> = vec![];
        for s in from.iter().filter(|s| s.level > 0.0) {
            if !many {
                add(&mut sum, &pcm(&s.file, s.start + x, s.start + y)?, s.level);
                continue;
            }
            // The sound of the parts, one after the other.
            let (x, y) = (sample(x), sample(y));
            let mut all = vec![0f32; (y - x) * 2];
            for (k, w) in range.windows(2).enumerate() {
                let (from, to) = (w[0].1.max(x), w[1].1.min(y));
                if from >= to {
                    continue;
                }
                let at = |i: usize| s.start + w[0].0 - a + (i - w[0].1) as f64 / RATE as f64;
                let v = pcm(&s.file, at(from), at(to))?;
                for (i, s) in v.chunks_exact(2).take(to - from).enumerate() {
                    let i = from + i;
                    let up = if k > 0 { ((i - w[0].1) as f32 / FADE as f32).min(1.0) } else { 1.0 };
                    let down = ((w[1].1 - i) as f32 / FADE as f32).min(1.0);
                    let o = (i - x) * 2;
                    all[o] = s[0] * up * down;
                    all[o + 1] = s[1] * up * down;
                }
            }
            add(&mut sum, &all, s.level);
        }
        Ok(sum)
    };
    // Second 0 of the new clip, in the times of the tracks.
    let start = if many { 0.0 } else { a };
    let level = |t: &Track| t.part.map_or(1.0, |p| how.parts[p]);
    // Other levels for the parts: the mix is made again from them.
    let mut mix: Option<Vec<Source>> = None;
    if tracks.iter().any(|t| level(t) != 1.0) {
        let mut m = vec![];
        for t in tracks.iter().filter(|t| t.part.is_some() && level(t) > 0.0) {
            m.push(source(t, level(t))?);
        }
        mix = Some(m);
    }
    // Another program wrote several tracks, and only one can stay: it gets the complete sound.
    let other = |t: &&Track| !t.video && t.part.is_none();
    if how.only_mix && tracks.iter().filter(other).count() > 1 {
        let mut all = vec![];
        for t in tracks.iter().filter(other) {
            all.push(source(t, 1.0)?);
        }
        let mut same = Overlap::new(all.len());
        let mut at = 0.0;
        while at < total {
            let to = (at + 30.0).min(total);
            let mut v = vec![];
            for s in &all {
                v.push(read(std::slice::from_ref(s), at, to)?);
            }
            same.add(&v);
            at = to;
        }
        let need = same.needed();
        if need.len() > 1 {
            for (i, s) in all.iter_mut().enumerate() {
                s.level = need.contains(&i) as u32 as f32;
            }
            mix = Some(all);
        }
        let mut nr = 0;
        only(&mut tracks, &mut |t| !other(&t) || { nr += 1; nr - 1 == need[0] });
    }
    // One part alone is the same as the mix.
    let stay = |t: &Track| t.part.is_none() || level(t) > 0.0 && !how.only_mix;
    let alone = tracks.iter().filter(|t| t.part.is_some() && stay(t)).count() < 2;
    only(&mut tracks, &mut |t| stay(t) && !(alone && t.part.is_some()));
    for t in tracks.iter_mut().filter(|t| !t.video) {
        let gain = how.gain * level(t);
        let new;
        // Only the mix of OpenClip is made again. It is the only track that is not a part.
        let from: &[Source] = match (&mix, t.part) {
            (Some(m), None) => m,
            // Frames of sound do not end where a part ends, so the sound of several parts is encoded again.
            _ if gain != 1.0 || how.bitrate > 0 || foreign || many => {
                new = [source(t, 1.0)?];
                &new
            }
            _ => continue,
        };
        own_sound(t, &mut |x, y| read(from, x, y), total, gain, start, how.bitrate)?;
    }
    if how.no_video {
        only(&mut tracks, &mut |t| !t.video);
        if tracks.is_empty() {
            return Err(damaged());
        }
    }
    // Windows reads an edit list that starts inside of the sound in the wrong direction: the sound comes late.
    // So the sound starts with the first complete frame, and up to 21 ms before it are silent.
    for t in tracks.iter_mut().filter(|t| !t.video && t.own.is_empty()) {
        let from = ((a * t.scale as f64).round() - 0.5) / t.scale as f64;
        if t.samples.iter().any(|s| t.time(s) > from) {
            t.keep(from, f64::MAX);
        }
    }
    write(&mut f, out, &ftyp, &tracks, start, start + total)?;
    Ok(joints)
}

impl Track {
    /// Get a sound track ready for its own file. Returns the place of second `a` in that file.
    /// Windows moves the sound in the wrong direction for an edit list. So the file starts with the first sample
    /// and has no list.
    fn alone(&mut self, a: f64) -> Option<f64> {
        let first = self.samples.first()?.dts as i64;
        let start = a - (first - self.zero) as f64 / self.scale as f64;
        self.zero = first;
        Some(start)
    }
}

/// One file from the picture of `video` and the first sound track of `sound`.
pub fn join(video: &Path, sound: Option<&Path>, out: &Path) -> io::Result<()> {
    let (mut f, ftyp, mut tracks) = open(video)?;
    only(&mut tracks, &mut |t| t.video);
    let v = tracks.first().ok_or_else(damaged)?;
    let end = v.samples.iter().map(|s| v.time(s) + s.len as f64 / v.scale as f64).fold(0.0, f64::max);
    if let Some(p) = sound {
        let (mut s, _, list) = open(p)?;
        if let Some(mut t) = list.into_iter().find(|t| !t.video) {
            for x in &mut t.samples {
                let at = t.own.len() as u64;
                load(&mut s, x.at, x.size as u64, &mut t.own)?;
                x.at = at | OWN;
            }
            t.keep(f64::MIN, end);
            tracks.push(t);
        }
    }
    only(&mut tracks, &mut |t| !t.samples.is_empty());
    write(&mut f, out, &ftyp, &tracks, 0.0, end)
}

/// Is this true for a picture track of the file?
fn any_picture(src: &Path, f: &dyn Fn(&Track) -> bool) -> bool {
    open(src).map_or(false, |x| x.2.iter().any(|t| t.video && f(t)))
}

/// OpenClip wrote this file: its picture track has that name.
pub fn is_ours(src: &Path) -> bool {
    any_picture(src, &|t| t.hdlr.windows(9).any(|w| w == b"OpenClip\0"))
}

/// Are there pictures in the file that no player shows? See the top of this file. `early`: only those before the start
/// of a part, they begin with a keyframe. After the end of a part there can be up to three.
pub fn hides(src: &Path, early: bool) -> bool {
    any_picture(src, &|t| t.samples.iter().any(|s| (s.key || !early) && t.hidden(s)))
}

/// The times of these pictures.
pub fn hidden(src: &Path) -> Vec<f64> {
    let tracks = open(src).map_or(vec![], |x| x.2);
    tracks.iter().filter(|t| t.video).flat_map(|t| t.samples.iter().filter(|s| t.hidden(s)).map(|s| t.time(s))).collect()
}

/// Is the picture H.264?
pub fn is_h264(src: &Path) -> bool {
    any_picture(src, &Track::h264)
}

/// Replace the sound of a track by newly encoded sound that starts at second `from`.
/// `read(x, y)` gives the sound between these seconds, and `len` is the length of all of it.
fn own_sound(t: &mut Track, read: &mut dyn FnMut(f64, f64) -> io::Result<Vec<f32>>, len: f64, gain: f32, from: f64, bitrate: u32) -> io::Result<()> {
    let bitrate = if bitrate > 0 { bitrate } else { crate::audio::AAC_BITRATE };
    let mut aac = Aac::new(bitrate)?;
    let (own, samples) = (&mut t.own, &mut t.samples);
    samples.clear();
    let mut put = |f: &[u8]| {
        samples.push(Sample { at: own.len() as u64 | OWN, size: f.len() as u32, dts: samples.len() as u64 * FRAME as u64, len: FRAME as u32, shift: 0, key: true, sets: false });
        own.extend_from_slice(f);
    };
    const N: usize = FRAME as usize * 2;
    let mut block = [0i16; N];
    // About 30 s at a time.
    const MANY: usize = 1400;
    let count = ((len * RATE as f64) as usize * 2).div_ceil(N);
    let mut pcm = vec![];
    // Two more blocks: the encoder gives its last frames only after new input.
    for i in 0..count + 2 {
        if i % MANY == 0 {
            let at = |i: usize| (i as f64 * FRAME as f64 / RATE as f64).min(len);
            pcm = if i < count { read(at(i), at(i + MANY))? } else { vec![] };
        }
        block.fill(0);
        for (o, x) in block.iter_mut().zip(pcm.get(i % MANY * N..).unwrap_or(&[])) {
            *o = (louder(*x, gain) * 32767.0) as i16;
        }
        aac.encode(&block, &mut put)?;
    }
    samples.truncate(count + 1);
    t.scale = RATE as u32;
    t.zero = crate::audio::AAC_DELAY - (from * RATE as f64) as i64;
    t.stsd = mp4::mp4a(bitrate);
    Ok(())
}

/// The time scale of the clip: fine enough for the edit lists.
const MOVIE: u32 = 48000;

/// What the index of the new file tells about the samples of one track, see `mp4::Trak`.
#[derive(Default)]
struct Tables {
    lengths: Vec<(u32, u32)>,
    shifts: Vec<(u32, u32)>,
    keys: Vec<u32>,
    data: mp4::Track,
}

fn write(f: &mut File, out: &Path, ftyp: &[u8], tracks: &[Track], a: f64, b: f64) -> io::Result<()> {
    let mut tables = vec![];
    let mut end = a;
    for t in tracks {
        end = end.min(t.time(&t.samples[0]));
        let mut x = Tables::default();
        for (i, s) in (1..).zip(&t.samples) {
            add_run(&mut x.lengths, s.len);
            add_run(&mut x.shifts, s.shift as u32);
            if s.key {
                x.keys.push(i);
            }
            x.data.sizes.push(s.size);
        }
        tables.push(x);
    }
    // The tracks alternate in parts of about 0.5 s: the track, and its first and last sample.
    let mut parts: Vec<(usize, usize, usize)> = vec![];
    let mut next = vec![0usize; tracks.len()];
    let (mut data, mut more) = (0u64, true);
    while more {
        end += 0.5;
        more = false;
        for (i, t) in tracks.iter().enumerate() {
            let (first, at) = (next[i], data);
            while let Some(s) = t.samples.get(next[i]).filter(|s| (s.dts as i64 - t.zero) as f64 / t.scale as f64 <= end) {
                data += s.size as u64;
                next[i] += 1;
            }
            if next[i] > first {
                parts.push((i, first, next[i]));
                tables[i].data.runs.push((at, (next[i] - first) as u32));
            }
            more |= next[i] < t.samples.len();
        }
    }
    let long = data > 0xf000_0000;
    let len = ((b - a) * MOVIE as f64) as u32;
    let index = |tables: &[Tables]| {
        let mut list = vec![];
        for (t, x) in tracks.iter().zip(tables) {
            let first = t.samples[0].dts;
            // Seconds from the start of the cut to the first sound of this track: silence.
            let place = (a * t.scale as f64).round() as i64 + t.zero - first as i64;
            let gap = if place < 0 { ((-place) as f64 * MOVIE as f64 / t.scale as f64) as u32 } else { 0 };
            list.push(Trak {
                // A part is off, but not when it is alone in the file.
                on: t.part.is_none() || tracks.len() == 1,
                id: list.len() as u32 + 1,
                len,
                edit: (!t.video).then(|| (gap, len.saturating_sub(gap), place.max(0) as u32)),
                place: &t.place,
                scale: t.scale,
                total: (t.length() - first) as u32,
                hdlr: &t.hdlr,
                head: &t.head,
                stsd: &t.stsd,
                lengths: &x.lengths,
                shifts: &x.shifts,
                keys: (x.keys.len() < t.samples.len()).then_some(&x.keys),
                data: &x.data,
            });
        }
        mp4::index(MOVIE, len, &list, long)
    };
    let mut buf = ftyp.to_vec();
    // The size of the index does not depend on the places in it.
    let start = (buf.len() + index(&tables).len() + if long { 16 } else { 8 }) as u64;
    tables.iter_mut().flat_map(|x| &mut x.data.runs).for_each(|r| r.0 += start);
    buf.extend(index(&tables));
    mp4::mdat(&mut buf, data, long);

    let mut w = File::create(out)?;
    for (i, first, last) in parts {
        let t = &tracks[i];
        let mut s = &t.samples[first..last];
        while let Some((x, rest)) = s.split_first() {
            s = rest;
            // Read what lies together in one step.
            let (from, mut n) = (x.at, x.size as u64);
            if x.sets {
                buf.extend_from_slice(&t.sets);
                n -= t.sets.len() as u64;
            }
            while let Some(x) = s.first().filter(|x| !x.sets && x.at == from + n && n < 1 << 26) {
                n += x.size as u64;
                s = &s[1..];
            }
            if from & OWN != 0 {
                let from = (from ^ OWN) as usize;
                buf.extend_from_slice(&t.own[from..from + n as usize]);
            } else {
                load(f, from, n, &mut buf)?;
            }
            if buf.len() > 1 << 20 {
                w.write_all(&buf)?;
                buf.clear();
            }
        }
    }
    w.write_all(&buf)?;
    w.sync_all()
}

/// The samples of the picture and of the mix, for tests: data, keyframe, frame number. And the box with the headers.
#[cfg(test)]
pub fn samples(src: &Path) -> (Vec<(Vec<u8>, bool, u64)>, Vec<Vec<u8>>, Vec<u8>) {
    let mut f = File::open(src).unwrap();
    let (_, tracks) = index(&mut f).unwrap();
    let mut get = |t: &Track| -> Vec<(Vec<u8>, bool, u64)> {
        let one = t.samples[0].len as u64;
        t.samples.iter().map(|s| {
            let mut v = vec![0; s.size as usize];
            f.seek(SeekFrom::Start(s.at)).unwrap();
            f.read_exact(&mut v).unwrap();
            (v, s.key, s.dts / one)
        }).collect()
    };
    let video = tracks.iter().find(|t| t.video).unwrap();
    let mix = tracks.iter().find(|t| !t.video && t.part.is_none());
    (get(video), mix.map_or(vec![], |t| get(t).into_iter().map(|x| x.0).collect()), video.stsd.clone())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::audio::{Coder, AAC_BITRATE};
    use crate::mp4::{self, AudioInfo, Frame, VideoInfo};

    /// A part from the middle goes out, and the start of the next part cannot be clean. The user must hear about it.
    #[test]
    fn hidden_pictures_in_the_middle() {
        let dir = std::env::temp_dir().join(format!("openclip-middle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let av1: Vec<u8> = vec![0x0a, 0x0f, 0, 0, 0, 0x4e, 0xab, 0xbf, 0xc3, 0x7e, 0, 0x10, 0xcc, 0x81, 1, 1, 0, 0x82];
        for (name, sps, pps) in [("av1", &av1[..], &[][..]), ("h264", &[0x67u8, 0x64, 0, 42, 1][..], &[0x68u8, 1, 2, 3][..])] {
            let (src, out) = (dir.join(format!("{name}.mp4")), dir.join(format!("{name} cut.mp4")));
            let frames: Vec<Frame> = (0..600u64).map(|i| Frame { data: [&[0, 0, 0, 12, 0x65][..], &[0xee; 3], &i.to_be_bytes()].concat().into(), key: i % 120 == 0, index: i }).collect();
            mp4::write(&src, &VideoInfo { width: 64, height: 64, fps: 60, sps, pps, pps2: None }, &frames, &[]).unwrap();
            // A keyframe is at each 2 s. So only the parts from 2 s and from 4 s start clean.
            for (parts, early) in [(&[(0.0, 1.0), (3.5, 5.0)][..], true), (&[(3.5, 5.0)], true), (&[(0.0, 1.0), (4.0, 5.0)], false), (&[(2.0, 3.0), (4.0, 1e9)], false)] {
                cut(&src, &out, parts, &Sound::SAME, &|_| 0.0, &|_, _, _| Ok(vec![]), &|_, _, _| Err(damaged())).unwrap();
                assert_eq!(hides(&out, true), early, "{name} {parts:?}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn size(t: &Track) -> (u32, u32) {
        (uint(&t.place[36..38]) as u32, uint(&t.place[40..42]) as u32)
    }

    /// A tone for each part of the sound.
    pub const TONES: [f32; 3] = [440.0, 1000.0, 3000.0];
    const NAMES: [&str; 3] = ["Game", "My program", "Microphone"];

    /// The picture of the clip OPENCLIP_TEST_FILE with new sound: the mix and three parts, each with its tone,
    /// written as the recorder does it. The tone of part 1 starts at second 2.
    pub fn clip_with_parts(out: &Path) -> f64 {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            windows::Win32::Media::MediaFoundation::MFStartup(windows::Win32::Media::MediaFoundation::MF_VERSION, 1).unwrap();
        }
        let mut f = File::open(std::env::var("OPENCLIP_TEST_FILE").unwrap()).unwrap();
        let (_, tracks) = index(&mut f).unwrap();
        let v = tracks.iter().find(|t| t.video).unwrap();
        let i = v.stsd.windows(4).position(|w| w == b"avcC").unwrap() + 4;
        let c = &v.stsd[i..];
        let n = u16::from_be_bytes([c[6], c[7]]) as usize;
        let (sps, r) = (&c[8..8 + n], &c[8 + n..]);
        let pps = &r[3..3 + u16::from_be_bytes([r[1], r[2]]) as usize];
        let fps = (v.scale as f64 / v.samples[0].len as f64).round() as u32;
        let frames: Vec<Frame> = v.samples.iter().enumerate().map(|(i, s)| {
            let mut d = vec![0; s.size as usize];
            f.seek(SeekFrom::Start(s.at)).unwrap();
            f.read_exact(&mut d).unwrap();
            Frame { data: d.into(), key: s.key, index: i as u64 }
        }).collect();
        let len = frames.len() as f64 / fps as f64;
        let on = |part: usize, k: i64| part != 1 || k >= 2 * RATE;
        let tone = |part: usize, k: i64| if on(part, k) { (k as f32 * TONES[part] * std::f32::consts::TAU / RATE as f32).sin() * 6000.0 } else { 0.0 };
        let sound: Vec<AudioInfo> = (0..4).map(|t| {
            let mut c = Coder::new_quiet().unwrap();
            let mut frames = vec![];
            for b in 0..(len * RATE as f64) as i64 / FRAME + 3 {
                let mut pcm = [0i16; FRAME as usize * 2];
                for i in 0..FRAME {
                    let k = b * FRAME + i;
                    let x = if t == 0 { (0..3).map(|p| tone(p, k)).sum() } else { tone(t - 1, k) };
                    (pcm[i as usize * 2], pcm[i as usize * 2 + 1]) = (x as i16, x as i16);
                }
                c.frame(&mut pcm, t != 2 || on(1, b * FRAME + FRAME - 1), &mut |f| frames.push(f)).unwrap();
            }
            AudioInfo { frames, lead_ms: 0, bitrate: AAC_BITRATE, name: if t == 0 { "OpenClip" } else { NAMES[t - 1] }.into() }
        }).collect();
        mp4::write(out, &VideoInfo { width: size(v).0, height: size(v).1, fps, sps, pps, pps2: None }, &frames, &sound).unwrap();
        len
    }

    /// Windows must play a beep at the right time in a new clip, after a cut, and with new sound.
    #[test]
    fn sound_at_the_right_time() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            windows::Win32::Media::MediaFoundation::MFStartup(windows::Win32::Media::MediaFoundation::MF_VERSION, windows::Win32::Media::MediaFoundation::MFSTARTUP_LITE).unwrap();
        }
        let dir = std::env::temp_dir().join(format!("openclip-sound-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |n: &str| dir.join(n);
        // The first sound of Windows' reader that is not silent. The first moment of a beep is soft.
        let beeps = |p: &Path| -> Vec<f64> {
            let v = unsafe { crate::media::pcm(p, 0.0, 9.0) }.unwrap();
            let (mut out, mut quiet) = (vec![], 9999);
            for (i, x) in v.iter().step_by(2).enumerate() {
                if x.abs() > 0.1 {
                    if quiet > 4800 {
                        out.push(i as f64 / RATE as f64);
                    }
                    quiet = 0;
                } else {
                    quiet += 1;
                }
            }
            out
        };
        let near = |p: &Path, want: &[f64], by: f64| {
            let got = beeps(p);
            println!("{}: {got:.4?}, right is {want:.4?}", p.file_name().unwrap().to_string_lossy());
            assert!(got.len() == want.len() && got.iter().zip(want).all(|(a, b)| (a - b).abs() < by));
        };
        // 2 s with a beep at 0.5 and 1.5 s. The sound starts 7 ms after the picture.
        let sound = |name: &str| {
            let mut c = Coder::new_quiet().unwrap();
            let mut frames = vec![];
            for b in 0..2 * RATE / FRAME + 3 {
                let mut pcm = [0i16; FRAME as usize * 2];
                for i in 0..FRAME {
                    let k = b * FRAME + i + 7 * RATE / 1000;
                    let x = if (k % RATE - RATE / 2) as u64 <= 3000 { ((k as f32 * 0.13).sin() * 15000.0) as i16 } else { 0 };
                    (pcm[i as usize * 2], pcm[i as usize * 2 + 1]) = (x, x);
                }
                c.frame(&mut pcm, true, &mut |f| frames.push(f)).unwrap();
            }
            AudioInfo { frames, lead_ms: 7, bitrate: AAC_BITRATE, name: name.into() }
        };
        let clip = |p: &Path, fps: u32, count: u64, names: &[&str]| {
            let sps = [0x67, 0x64, 0x00, 0x2a, 0xac, 0x2b, 0x40, 0x3c, 0x01, 0x13, 0xf2, fps as u8];
            let frames: Vec<Frame> = (0..count).map(|i| Frame { data: vec![0, 0, 0, 1, 0x65].into(), key: i % 30 == 0, index: i }).collect();
            mp4::write(p, &VideoInfo { width: 1920, height: 1080, fps, sps: &sps, pps: &[0x68, 0xee, 0x3c, 0x80], pps2: None }, &frames, &names.iter().map(|n| sound(n)).collect::<Vec<_>>()).unwrap();
        };
        let (a, b, out) = (file("a.mp4"), file("b.mp4"), file("cut.mp4"));
        clip(&a, 60, 120, &["OpenClip"]);
        clip(&b, 50, 101, &["OpenClip", NAMES[0], NAMES[2]]);
        near(&a, &[0.5, 1.5], 0.002);
        for (from, bitrate) in [(0.0, 0), (0.2, 0), (0.21, 0), (0.2, 128_000), (0.21, 128_000)] {
            cut(&a, &out, &[(from, 9.0)], &Sound { bitrate, ..Sound::SAME }, &|_| 0.0, &|p, x, y| unsafe { crate::media::pcm(p, x, y) }.map_err(|e| bad(&e.message())), &|_, _, _| Err(bad("no encoder here"))).unwrap();
            near(&out, &[0.5 - from, 1.5 - from], 0.002);
        }
        // Several parts: the sound of each one stays with its pictures.
        for (src, parts, want) in [
            (&a, vec![(0.2, 0.8), (1.2, 9.0)], vec![0.3, 0.9]),
            (&a, vec![(0.4, 1.0), (1.0, 9.0)], vec![0.1, 1.1]),
            (&b, vec![(0.42, 0.62), (0.7, 0.9), (1.1, 1.3), (1.4, 9.0)], vec![0.08, 0.7]),
        ] {
            let joints = cut(src, &out, &parts, &Sound::SAME, &|_| 0.0, &|p, x, y| unsafe { crate::media::pcm(p, x, y) }.map_err(|e| bad(&e.message())), &|_, _, _| Err(bad("no encoder here"))).unwrap();
            assert_eq!(joints.len(), parts.len());
            near(&out, &want, 0.002);
        }
        for f in ["a.mp4", "b.mp4", "cut.mp4"] {
            let _ = std::fs::remove_file(file(f));
        }
        let _ = std::fs::remove_dir(&dir);
    }

    /// Which tracks are the separate sounds, in clips of this version, of older ones and of other programs.
    #[test]
    fn names_of_parts() {
        let file = std::env::temp_dir().join(format!("openclip-names-{}.mp4", std::process::id()));
        let sps = [0x67, 0x64, 0x00, 0x2a, 0xac, 0x2b, 0x40, 0x3c, 0x01, 0x13, 0xf2, 60];
        let long = "n".repeat(200);
        for (names, want) in [
            (&["OpenClip", "Game", "Voice", "Microphone"][..], &["Game", "Voice chat", "Microphone"][..]),
            (&["OpenClip", "Voice chat", "Desktop sound"], &["Voice chat", "Desktop sound"]),
            (&["OpenClip", "Spotify", "Caf\u{e9}", &long, "Game", "Microphone"], &["Spotify", "Caf\u{e9}", &long, "Game", "Microphone"]),
            (&["OpenClip"], &[]),
            // Another program: its tracks have other names, and no mix of OpenClip is there.
            (&["Mix", "Desktop", "Mic"], &[]),
        ] {
            let frames: Vec<Frame> = (0..30).map(|i| Frame { data: vec![0, 0, 0, 1, 0x65].into(), key: i == 0, index: i }).collect();
            let sound: Vec<AudioInfo> = names.iter().map(|n| AudioInfo { frames: (0..20).map(|_| vec![1u8; 9].into()).collect(), lead_ms: 0, bitrate: AAC_BITRATE, name: n.to_string() }).collect();
            let _ = std::fs::remove_file(&file);
            mp4::write(&file, &VideoInfo { width: 640, height: 360, fps: 60, sps: &sps, pps: &[0x68, 0xee, 0x3c, 0x80], pps2: None }, &frames, &sound).unwrap();
            assert_eq!(parts(&file).0, want);
        }
        std::fs::remove_file(&file).unwrap();
    }

    /// A clip with more than 4 GB: each sample has its right place. Only the index, without the data.
    #[test]
    fn large_clips() {
        let store = crate::ring::Store::new().unwrap();
        let sps = [0x67, 0x64, 0x00, 0x2a, 0xac, 0x2b, 0x40, 0x3c, 0x01, 0x13, 0xf2, 60];
        for size in [10_000_000, 30_000_000] {
            let frames: Vec<Frame> = (0..200).map(|i| Frame { data: crate::ring::large(&store, size), key: i % 30 == 0, index: i }).collect();
            let sound = AudioInfo { frames: (0..150).map(|_| vec![1u8; 9].into()).collect(), lead_ms: 0, bitrate: AAC_BITRATE, name: "OpenClip".into() };
            let (head, data) = mp4::header(&VideoInfo { width: 640, height: 360, fps: 60, sps: &sps, pps: &[0x68, 0xee, 0x3c, 0x80], pps2: None }, &frames, &[sound]);
            assert_eq!(data, 200 * size as u64 + 150 * 9);
            let end = head.len() as u64 + data;
            let moov = need(&head, b"moov").unwrap();
            let mut all: Vec<(u64, u64)> = { let mut d = moov; std::iter::from_fn(move || next_box(&mut d)) }.filter(|b| b.0 == *b"trak").flat_map(|t| { let mut v = vec![]; track(t.2, 1000, end, &mut v).unwrap(); v.remove(0).samples }).map(|s| (s.at, s.at + s.size as u64)).collect();
            all.sort();
            assert!(all.len() == 350 && all[0].0 == head.len() as u64 && all[349].1 == end && all.windows(2).all(|w| w[0].1 == w[1].0));
            // The box with the data tells its length in one of two ways.
            let m = head.windows(4).rposition(|w| w == b"mdat").unwrap();
            let long = end > u32::MAX as u64;
            assert_eq!(if long { be64(&head, m + 4).unwrap() } else { be32(&head, m - 4).unwrap() as u64 }, data + head.len() as u64 - m as u64 + 4);
        }
    }

    /// A damaged file gives an error, it never ends the program. Each file has some wrong bytes in its index.
    #[test]
    fn damaged_files() {
        let dir = std::env::temp_dir().join(format!("openclip-damaged-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (good, test, out) = (dir.join("good.mp4"), dir.join("test"), dir.join("out.mp4"));
        let sps = [0x67, 0x64, 0x00, 0x2a, 0xac, 0x2b, 0x40, 0x3c, 0x01, 0x13, 0xf2, 60];
        let frames: Vec<Frame> = (0..90).map(|i| Frame { data: vec![0, 0, 0, 1, 0x65].into(), key: i % 30 == 0, index: i }).collect();
        let sound = |name: &str| AudioInfo { frames: (0..70).map(|_| vec![1u8; 9].into()).collect(), lead_ms: 0, bitrate: AAC_BITRATE, name: name.into() };
        mp4::write(&good, &VideoInfo { width: 640, height: 360, fps: 60, sps: &sps, pps: &[0x68, 0xee, 0x3c, 0x80], pps2: None }, &frames, &[sound("OpenClip"), sound(NAMES[0]), sound(NAMES[1])]).unwrap();
        let mp4 = std::fs::read(&good).unwrap();
        // Header, segment, one track, a cluster with three blocks.
        let el = |id: &[u8], v: &[u8]| [id, &[0x40 | (v.len() >> 8) as u8, v.len() as u8], v].concat();
        let track = el(&[0xAE], &[el(&[0xD7], &[1]), el(&[0x83], &[1]), el(&[0x86], b"V_MPEG4/ISO/AVC"), el(&[0x63, 0xA2], &[1; 20]), el(&[0xE0], &[el(&[0xB0], &[2, 0]), el(&[0xBA], &[1, 0])].concat())].concat());
        let block = |t: u8| el(&[0xA3], &[0x81, 0, t, 0x80, 5, 5, 5]);
        let seg = [el(&[0x16, 0x54, 0xAE, 0x6B], &track), el(&[0x1F, 0x43, 0xB6, 0x75], &[el(&[0xE7], &[0]), block(0), block(16), block(33)].concat())].concat();
        let mkv = [el(&[0x1A, 0x45, 0xDF, 0xA3], &[]), el(&[0x18, 0x53, 0x80, 0x67], &seg)].concat();
        let run = |d: &[u8]| {
            std::fs::write(&test, d).unwrap();
            parts(&test);
            let ok = is_h264(&test);
            for parts in [&[(0.4, 1.2)][..], &[(0.1, 0.5), (0.7, 1.2)]] {
                let _ = cut(&test, &out, parts, &Sound::SAME, &|_| 0.0, &|_, _, _| Err(bad("no sound here")), &|_, _, _| Err(bad("no encoder here")));
            }
            ok
        };
        assert!(run(&mp4) && run(&mkv));
        let mut x = 1u32;
        let mut next = |n: usize| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as usize % n
        };
        for (d, index) in [(&mp4, mp4.len() - 90 * 5 - 210 * 9), (&mkv, mkv.len())] {
            for i in 0..1500 {
                let mut d = d.clone();
                for _ in 0..1 + i % 3 {
                    let at = next(index);
                    d[at] = [0, 1, 0x7f, 0x80, 0xff, next(256) as u8][next(6)];
                }
                if i % 5 == 0 {
                    d.truncate(next(index));
                }
                run(&d);
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Decode order I P B B P B B, 10 ticks each: the cut keeps the order and the times, also with B frames.
    #[test]
    fn b_frames_keep_their_time() {
        let show = [0, 3, 1, 2, 6, 4, 5];
        let samples = show.iter().enumerate().map(|(i, s)| Sample { at: 0, size: 1, dts: i as u64 * 1000, len: 1000, shift: (s + 2 - i as i32) * 1000, key: i == 0, sets: false }).collect();
        let mut t = Track { video: true, part: None, name: String::new(), on: true, scale: 60000, place: [0; 44], hdlr: vec![], head: vec![], stsd: vec![], samples, zero: 2000, own: vec![], sets: vec![] };
        // From picture 2 to the end of picture 5. Two early pictures, one late picture, one tick each.
        t.hide_outside(2.0 / 60.0, 6.0 / 60.0);
        let at: Vec<i64> = t.samples.iter().map(|s| s.dts as i64 + s.shift as i64).collect();
        assert_eq!(at, [0, 1002, 1, 2, 4002, 2002, 3002]);
        assert_eq!(t.samples.iter().map(|s| s.len).sum::<u32>(), 4003);
        assert!((t.time(&t.samples[3]) - 2.0 / 60.0).abs() < 1e-9);
    }

    #[test]
    fn tracks_overlap() {
        let mut seed = 5u32;
        let mut noise = |loud: f32| -> Vec<f32> {
            (0..20000).map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                ((seed >> 19) as f32 / 4096.0 - 1.0) * loud
            }).collect()
        };
        let (game, mic, none) = (noise(0.3), noise(0.05), vec![0.0; 20000]);
        let mix: Vec<f32> = game.iter().zip(&mic).map(|(a, b)| a + b).collect();
        let need = |v: &[&Vec<f32>]| {
            let mut o = Overlap::new(v.len());
            // In two pieces, as the player does it.
            for k in [0..9000, 9000..20000] {
                o.add(&v.iter().map(|x| x[k.clone()].to_vec()).collect::<Vec<_>>());
            }
            o.needed()
        };
        assert_eq!(need(&[&mix, &game, &mic]), [0]);
        assert_eq!(need(&[&game, &mic, &mix]), [2]);
        assert_eq!(need(&[&game, &mic]), [0, 1]);
        assert_eq!(need(&[&mix, &mic]), [0]);
        assert_eq!(need(&[&game, &game, &none]), [0]);
        assert_eq!(need(&[&game, &none]), [0, 1]);
        assert_eq!(need(&[&none, &none]), [0, 1]);
        let sure = |v: &[&Vec<f32>]| {
            let mut o = Overlap::new(v.len());
            o.add(&v.iter().map(|x| x.to_vec()).collect::<Vec<_>>());
            o.sure()
        };
        assert!(sure(&[&mix, &game, &mic]) && sure(&[&game, &mic]) && sure(&[&game, &game, &none]));
        assert!(!sure(&[&game, &none]) && !sure(&[&none, &none]) && !Overlap::new(2).sure());
    }

    #[test]
    #[ignore]
    fn write_parts() {
        let out = std::path::PathBuf::from(std::env::var("OPENCLIP_TEST_OUT").unwrap()).join("parts.mp4");
        println!("{:.2} s, {} KB", clip_with_parts(&out), std::fs::metadata(&out).unwrap().len() / 1000);
    }
}
