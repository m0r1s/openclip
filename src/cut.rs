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

use crate::audio::{Aac, FRAME, PARTS, RATE};
use crate::mp4::{bx, mp4a, u16b, u32b, zeros, MATRIX};
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

fn bad(t: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, t.to_string())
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
    /// One of `audio::PARTS`: a separate sound that is also in the mix. Players must not play it.
    part: Option<usize>,
    scale: u32,
    size: (u32, u32),
    /// Complete boxes, taken over without a change.
    hdlr: Vec<u8>,
    head: Vec<u8>,
    stsd: Vec<u8>,
    tkhd_matrix: [u32; 9],
    samples: Vec<Sample>,
    /// The place in the track that is second 0 of the clip. In the time scale of the track.
    zero: i64,
    /// New data, see `OWN`.
    own: Vec<u8>,
    /// The parameter sets for keyframes after a part with other ones.
    sets: Vec<u8>,
}

fn be32(d: &[u8], i: usize) -> io::Result<u32> {
    d.get(i..i + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap())).ok_or(bad("short box"))
}
/// The first byte of a box tells how long its numbers are.
fn version(d: &[u8]) -> io::Result<u8> {
    d.first().copied().ok_or(bad("empty box"))
}

fn be64(d: &[u8], i: usize) -> io::Result<u64> {
    Ok((be32(d, i)? as u64) << 32 | be32(d, i + 4)? as u64)
}

/// The boxes inside of `d`: name, complete box, content.
fn boxes(d: &[u8]) -> Vec<([u8; 4], &[u8], &[u8])> {
    let (mut v, mut i) = (vec![], 0);
    while i + 8 <= d.len() {
        let mut n = u32::from_be_bytes(d[i..i + 4].try_into().unwrap()) as usize;
        let mut h = 8;
        if n == 1 && i + 16 <= d.len() {
            n = u64::from_be_bytes(d[i + 8..i + 16].try_into().unwrap()) as usize;
            h = 16;
        } else if n == 0 {
            n = d.len() - i;
        }
        if n < h || n > d.len() - i {
            break;
        }
        v.push((d[i + 4..i + 8].try_into().unwrap(), &d[i..i + n], &d[i + h..i + n]));
        i += n;
    }
    v
}

fn find<'a>(d: &'a [u8], name: &[u8; 4]) -> Option<(&'a [u8], &'a [u8])> {
    boxes(d).into_iter().find(|b| b.0 == *name).map(|b| (b.1, b.2))
}

fn need<'a>(d: &'a [u8], name: &[u8; 4]) -> io::Result<&'a [u8]> {
    find(d, name).map(|b| b.1).ok_or_else(|| bad(&format!("no {}", String::from_utf8_lossy(name))))
}

// ---------------------------------------------------------------- mkv

/// One element of an mkv file: id, start of the content, length.
fn element(f: &mut io::BufReader<&File>, at: u64, end: u64) -> io::Result<(u32, u64, u64)> {
    let now = f.stream_position()?;
    f.seek_relative(at as i64 - now as i64)?;
    let mut number = |keep: bool| -> io::Result<(u64, u64)> {
        let mut b = [0u8];
        f.read_exact(&mut b)?;
        let n = b[0].leading_zeros() as u64 + 1;
        if n > 8 {
            return Err(bad("mkv"));
        }
        let mut v = if keep || n == 8 { b[0] as u64 * keep as u64 } else { (b[0] & (0xff >> n)) as u64 };
        let mut ones = b[0] | (0xffu32 << (8 - n)) as u8 == 0xff;
        for _ in 1..n {
            f.read_exact(&mut b)?;
            v = v << 8 | b[0] as u64;
            ones &= b[0] == 0xff;
        }
        // All ones: the length is not known. The element goes to the end.
        Ok((if ones && !keep { u64::MAX } else { v }, n))
    };
    let (id, a) = number(true)?;
    let (len, b) = number(false)?;
    let from = at + a + b;
    Ok((id as u32, from, len.min(end.saturating_sub(from))))
}

/// The tracks of an mkv file, as if they came from an mp4 file.
fn mkv(f: &File) -> io::Result<Vec<Track>> {
    let end = f.metadata()?.len();
    let mut rd = io::BufReader::with_capacity(1 << 16, f);
    let (seg_id, seg, n) = {
        let (_, a, n) = element(&mut rd, 0, end)?;
        element(&mut rd, a + n, end)?
    };
    if seg_id != 0x18538067 {
        return Err(bad("no mkv segment"));
    }
    let mut unit = 1_000_000u64;
    // Number of the track and what is known about it.
    let mut list: Vec<(u64, Track)> = vec![];
    let read = |rd: &mut io::BufReader<&File>, at: u64, n: u64| -> io::Result<Vec<u8>> {
        let now = rd.stream_position()?;
        rd.seek_relative(at as i64 - now as i64)?;
        let mut v = vec![0; n.min(1 << 20) as usize];
        rd.read_exact(&mut v)?;
        Ok(v)
    };
    let uint = |v: &[u8]| v.iter().fold(0u64, |a, b| a << 8 | *b as u64);
    // The segment, and the parents inside of it that matter, as a stack of ends.
    let mut at = seg;
    let mut cluster = 0u64;
    let stop = seg + n;
    while at + 2 < stop {
        let Ok((id, from, n)) = element(&mut rd, at, stop) else { break };
        at = from + n;
        match id {
            // Information, cluster, group: go into them.
            0x1549A966 | 0x1F43B675 | 0xA0 => at = from,
            0x2AD7B1 => unit = uint(&read(&mut rd, from, n)?).max(1),
            0xE7 => cluster = uint(&read(&mut rd, from, n)?),
            0x1654AE6B => {
                let d = read(&mut rd, from, n)?;
                for (_, t) in small(&d).into_iter().filter(|e| e.0 == 0xAE) {
                    if let Some(t) = mkv_track(t) {
                        list.push(t);
                    }
                }
            }
            0xA3 | 0xA1 => {
                let h = read(&mut rd, from, n.min(8))?;
                let k = h.first().map_or(8, |x| x.leading_zeros() as usize + 1);
                if h.len() < k + 3 {
                    break;
                }
                let nr = uint(&h[..k]) & !(1 << (7 * k));
                let time = cluster as i64 + i16::from_be_bytes([h[k], h[k + 1]]) as i64;
                if let Some((_, t)) = list.iter_mut().find(|t| t.0 == nr) {
                    if h[k + 2] & 0x06 != 0 && !t.foreign() {
                        return Err(bad("mkv lacing"));
                    }
                    let head = k as u64 + 3;
                    // A block in a group is a keyframe when it has no reference. That comes after it.
                    t.samples.push(Sample { at: from + head, size: (n - head) as u32, dts: time.max(0) as u64, len: 0, shift: 0, key: id == 0xA1 || h[k + 2] & 0x80 != 0, sets: false });
                }
            }
            0xFB => {
                if let Some(s) = list.iter_mut().filter_map(|t| t.1.samples.last_mut()).max_by_key(|s| s.at) {
                    s.key = false;
                }
            }
            _ => {}
        }
    }
    let mut out = vec![];
    for (_, mut t) in list {
        if t.samples.is_empty() {
            continue;
        }
        let scale = t.scale as u64;
        // The times are display times. The decode times are the same times in order.
        let show: Vec<u64> = t.samples.iter().map(|s| (s.dts as u128 * unit as u128 * scale as u128 / 1_000_000_000) as u64).collect();
        let mut dts = show.clone();
        dts.sort();
        let n = dts.len();
        for i in 0..n {
            let s = &mut t.samples[i];
            if t.video {
                let len = if i + 1 < n { dts[i + 1] - dts[i] } else if n > 1 { dts[i] - dts[i - 1] } else { scale / 60 };
                (s.dts, s.len, s.shift) = (dts[i], len as u32, (show[i] as i64 - dts[i] as i64) as i32);
            } else {
                // Sound has frames of 1024 samples. The times in the file are rounded.
                (s.dts, s.len, s.key) = (i as u64 * 1024, 1024, true);
            }
        }
        if !t.video {
            t.zero = -(show[0] as i64);
        }
        out.push(t);
    }
    Ok(out)
}

/// The elements in a small part that is in memory.
fn small(d: &[u8]) -> Vec<(u32, &[u8])> {
    let (mut v, mut i) = (vec![], 0);
    while i + 1 < d.len() {
        let a = d[i].leading_zeros() as usize + 1;
        let id = d[i..(i + a).min(d.len())].iter().fold(0u32, |x, b| x << 8 | *b as u32);
        i += a;
        let Some(b) = d.get(i).map(|x| x.leading_zeros() as usize + 1).filter(|b| *b <= 8 && i + b <= d.len()) else { break };
        let n = d[i..i + b].iter().fold(0u64, |x, y| x << 8 | *y as u64) & !(1u64 << (7 * b));
        i += b;
        let end = i.saturating_add(n as usize).min(d.len());
        v.push((id, &d[i..end]));
        i = end;
    }
    v
}

fn mkv_track(d: &[u8]) -> Option<(u64, Track)> {
    let e = small(d);
    let get = |id: u32| e.iter().find(|x| x.0 == id).map(|x| x.1);
    let uint = |v: &[u8]| v.iter().fold(0u64, |a, b| a << 8 | *b as u64);
    let part = |outer: u32, id: u32| get(outer).and_then(|o| small(o).into_iter().find(|x| x.0 == id).map(|x| x.1.to_vec()));
    let nr = uint(get(0xD7)?);
    let private = get(0x63A2).unwrap_or(&[]);
    let mut stsd = vec![];
    let mut head = vec![];
    let mut hdlr = vec![];
    let (video, sample, config) = match get(0x86)? {
        // Each other sound: a track without a header, see `Track::foreign`.
        _ if get(0x83) == Some(&[2]) && get(0x86) != Some(b"A_AAC") => (false, b"none", b"none"),
        b"V_AV1" => (true, b"av01", b"av1C"),
        b"V_MPEG4/ISO/AVC" => (true, b"avc1", b"avcC"),
        b"V_MPEGH/ISO/HEVC" => (true, b"hvc1", b"hvcC"),
        b"A_AAC" => (false, b"mp4a", b"esds"),
        _ => return None,
    };
    bx(&mut hdlr, b"hdlr", |m| {
        zeros(m, 8);
        m.extend_from_slice(if video { b"vide" } else { b"soun" });
        zeros(m, 13);
    });
    let (mut scale, mut size) = (90000, (0, 0));
    if video {
        let (w, h) = (uint(&part(0xE0, 0xB0)?) as u32, uint(&part(0xE0, 0xBA)?) as u32);
        size = (w << 16, h << 16);
        bx(&mut head, b"vmhd", |m| {
            u32b(m, 1);
            zeros(m, 8);
        });
        bx(&mut stsd, b"stsd", |m| {
            u32b(m, 0);
            u32b(m, 1);
            bx(m, sample, |m| {
                zeros(m, 6);
                u16b(m, 1);
                zeros(m, 16);
                u16b(m, w as u16);
                u16b(m, h as u16);
                u32b(m, 0x480000);
                u32b(m, 0x480000);
                u32b(m, 0);
                u16b(m, 1);
                zeros(m, 32);
                u16b(m, 24);
                u16b(m, 0xffff);
                bx(m, config, |m| m.extend_from_slice(private));
            });
        });
    } else {
        let rate = match part(0xE1, 0xB5) {
            Some(v) if v.len() == 8 => f64::from_be_bytes(v.try_into().unwrap()),
            Some(v) if v.len() == 4 => f32::from_be_bytes(v.try_into().unwrap()) as f64,
            _ => 8000.0,
        };
        scale = rate as u32;
        let channels = part(0xE1, 0x9F).map_or(1, |v| uint(&v));
        bx(&mut head, b"smhd", |m| zeros(m, 8));
        if sample != b"none" { bx(&mut stsd, b"stsd", |m| {
            u32b(m, 0);
            u32b(m, 1);
            bx(m, sample, |m| {
                zeros(m, 6);
                u16b(m, 1);
                zeros(m, 8);
                u16b(m, channels as u16);
                u16b(m, 16);
                u32b(m, 0);
                u32b(m, scale << 16);
                bx(m, config, |m| {
                    let n = private.len() as u8;
                    u32b(m, 0);
                    m.extend_from_slice(&[3, 23 + n, 0, 1, 0, 4, 15 + n, 0x40, 0x15, 0, 0, 0]);
                    zeros(m, 8);
                    m.extend_from_slice(&[5, n]);
                    m.extend_from_slice(private);
                    m.extend_from_slice(&[6, 1, 2]);
                });
            });
        }) }
    }
    Some((nr, Track { video, part: None, scale: scale.max(1), size, hdlr, head, stsd, tkhd_matrix: MATRIX, samples: vec![], zero: 0, own: vec![], sets: vec![] }))
}

/// Read the index of a file: the `ftyp` box and all sound and picture tracks.
fn index(f: &mut File) -> io::Result<(Vec<u8>, Vec<Track>)> {
    let end = f.metadata()?.len();
    let mut four = [0u8; 4];
    f.read_exact(&mut four)?;
    if four == [0x1A, 0x45, 0xDF, 0xA3] {
        let mut ftyp = vec![];
        bx(&mut ftyp, b"ftyp", |m| {
            m.extend_from_slice(b"isom");
            u32b(m, 0x200);
            m.extend_from_slice(b"isomiso2mp41");
        });
        return Ok((ftyp, mkv(f)?));
    }
    let (mut at, mut ftyp, mut moov) = (0u64, vec![], None);
    while at + 8 <= end {
        let mut h = [0u8; 16];
        f.seek(SeekFrom::Start(at))?;
        f.read_exact(&mut h[..8])?;
        let mut n = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
        if n == 1 {
            f.read_exact(&mut h[8..])?;
            n = u64::from_be_bytes(h[8..].try_into().unwrap());
        } else if n == 0 {
            n = end - at;
        }
        if n < 8 || n > end - at {
            break;
        }
        match &h[4..8] {
            b"moof" => return Err(bad("fragmented file")),
            b"ftyp" | b"moov" if n < 1 << 28 => {
                let mut b = vec![0; n as usize];
                f.seek(SeekFrom::Start(at))?;
                f.read_exact(&mut b)?;
                if &h[4..8] == b"ftyp" { ftyp = b } else { moov = Some(b) }
            }
            _ => {}
        }
        at += n;
    }
    let moov = moov.ok_or(bad("no index"))?;
    let moov = need(&moov, b"moov")?;
    let mvhd = need(moov, b"mvhd")?;
    let movie = be32(mvhd, if version(mvhd)? == 1 { 20 } else { 12 })?.max(1);
    let mut v = vec![];
    for t in boxes(moov).into_iter().filter(|b| &b.0 == b"trak") {
        if let Some(t) = track(t.2, movie, end)? {
            v.push(t);
        }
    }
    Ok((ftyp, v))
}

/// `size` = the length of the file.
fn track(t: &[u8], movie: u32, size: u64) -> io::Result<Option<Track>> {
    let mdia = need(t, b"mdia")?;
    let (hdlr, h) = find(mdia, b"hdlr").ok_or(bad("no hdlr"))?;
    let video = match h.get(8..12) {
        Some(b"vide") => true,
        Some(b"soun") => false,
        _ => return Ok(None),
    };
    let mdhd = need(mdia, b"mdhd")?;
    let scale = be32(mdhd, if version(mdhd)? == 1 { 20 } else { 12 })?.max(1);
    let minf = need(mdia, b"minf")?;
    let head = find(minf, if video { b"vmhd" } else { b"smhd" }).ok_or(bad("no media header"))?.0.to_vec();
    let stbl = need(minf, b"stbl")?;
    let stsd = find(stbl, b"stsd").ok_or(bad("no stsd"))?.0.to_vec();
    let tkhd = need(t, b"tkhd")?;
    let m = if version(tkhd)? == 1 { 52 } else { 40 };
    let mut tkhd_matrix = MATRIX;
    for (i, x) in tkhd_matrix.iter_mut().enumerate() {
        *x = be32(tkhd, m + 4 * i)?;
    }

    // Sizes, then the place of each sample by its chunk.
    let z = need(stbl, b"stsz")?;
    let (same, count) = (be32(z, 4)?, be32(z, 8)? as usize);
    if count == 0 {
        return Ok(None);
    }
    // A damaged file can tell any number here. Each sample has at least one byte in the file.
    if same as u64 * count as u64 > size {
        return Err(bad("more samples than data"));
    }
    let mut samples = Vec::with_capacity(count.min(z.len() / 4 + 1));
    for i in 0..count {
        let size = if same > 0 { same } else { be32(z, 12 + 4 * i)? };
        samples.push(Sample { at: 0, size, dts: 0, len: 0, shift: 0, key: true, sets: false });
    }
    let (co, wide) = match find(stbl, b"stco") {
        Some(b) => (b.1, false),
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
            at += s.size as u64;
            i += 1;
        }
    }
    if i < count {
        return Err(bad("samples without a place"));
    }
    if samples.iter().any(|s| s.at.saturating_add(s.size as u64) > size) {
        return Err(bad("samples after the end of the file"));
    }
    // Times
    let tt = need(stbl, b"stts")?;
    let (mut i, mut dts) = (0, 0u64);
    for k in 0..be32(tt, 4)? as usize {
        let (n, d) = (be32(tt, 8 + 8 * k)?, be32(tt, 12 + 8 * k)?);
        for _ in 0..n {
            let Some(s) = samples.get_mut(i) else { break };
            (s.dts, s.len) = (dts, d);
            dts += d as u64;
            i += 1;
        }
    }
    if let Some((_, ct)) = find(stbl, b"ctts") {
        let mut i = 0;
        for k in 0..be32(ct, 4)? as usize {
            let (n, d) = (be32(ct, 8 + 8 * k)?, be32(ct, 12 + 8 * k)? as i32);
            for _ in 0..n {
                let Some(s) = samples.get_mut(i) else { break };
                s.shift = d;
                i += 1;
            }
        }
    }
    if let Some((_, ss)) = find(stbl, b"stss") {
        samples.iter_mut().for_each(|s| s.key = false);
        for k in 0..be32(ss, 4)? as usize {
            if let Some(s) = samples.get_mut((be32(ss, 8 + 4 * k)? as usize).wrapping_sub(1)) {
                s.key = true;
            }
        }
    }
    // The edit list: empty time at the start, then the first place that is played.
    let mut zero = 0i64;
    if let Some((_, e)) = find(t, b"edts").and_then(|b| find(b.1, b"elst")) {
        let long = version(e)? == 1;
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
    let frame = if video { (be32(tkhd, m + 36)?, be32(tkhd, m + 40)?) } else { (0, 0) };
    // Only OpenClip has tracks with these names that are off.
    let name = h.get(24..).unwrap_or(&[]).split(|b| *b == 0).next().unwrap_or(&[]);
    let part = PARTS.iter().position(|p| p.as_bytes() == name).filter(|_| !video && be32(tkhd, 0).map_or(false, |f| f & 1 == 0));
    Ok(Some(Track { video, part, scale, size: frame, hdlr: hdlr.to_vec(), head, stsd, tkhd_matrix, samples, zero, own: vec![], sets: vec![] }))
}

impl Track {
    /// Sound that OpenClip cannot take over as it is, for example Opus in an mkv file.
    fn foreign(&self) -> bool {
        !self.video && self.stsd.is_empty()
    }
    /// Display time of a sample in seconds of the clip.
    fn time(&self, s: &Sample) -> f64 {
        (s.dts as i64 + s.shift as i64 - self.zero) as f64 / self.scale as f64
    }
}

/// The parameter sets of an H.264 track, as they are in the data: each one after its length in 4 bytes.
fn sets(stsd: &[u8]) -> io::Result<Vec<u8>> {
    let short = || bad("short avcC");
    let i = stsd.windows(4).position(|w| w == b"avcC").ok_or(bad("no avcC"))? + 4;
    let c = &stsd[i..];
    // The new pictures have lengths of 4 bytes, so the old ones must have them too.
    if c.get(4).ok_or_else(short)? & 3 != 3 {
        return Err(bad("short lengths"));
    }
    let (mut out, mut i) = (vec![], 5);
    for mask in [0x1f, 0xff] {
        let count = c.get(i).ok_or_else(short)? & mask;
        i += 1;
        for _ in 0..count {
            let n = c.get(i..i + 2).map(|n| u16::from_be_bytes([n[0], n[1]]) as usize).ok_or_else(short)?;
            u32b(&mut out, n as u32);
            out.extend_from_slice(c.get(i + 2..i + 2 + n).ok_or_else(short)?);
            i += 2 + n;
        }
    }
    Ok(out)
}

/// Encodes the pictures between two seconds of the clip to a new file: each one, in the same size, and no others.
pub type Encode<'a> = &'a dyn Fn(f64, f64, &Path) -> io::Result<()>;

impl Track {
    /// The part from sample `first` to `last` and from second `a` to `b`, without the pictures before `a`.
    /// None: there are none, or it is not possible for this file.
    fn clean_start(&self, f: &mut File, (first, last): (usize, usize), a: f64, b: f64, step: &Path, encode: Encode) -> io::Result<Option<Track>> {
        let v = &self.samples[first..=last];
        let shown = |s: &Sample| s.dts as i64 + s.shift as i64;
        let place = |t: f64| (t * self.scale as f64).round() as i64 + self.zero;
        // The same first picture as in `hide_outside`.
        let from = place(a) - v[0].len as i64 / 2;
        if self.stsd.get(20..24) != Some(b"avc1") || self.tkhd_matrix != MATRIX || !v.iter().any(|s| shown(s) <= from) {
            return Ok(None);
        }
        let old_sets = sets(&self.stsd)?;
        let start = v.iter().map(shown).filter(|t| *t > from).min().ok_or(bad("no picture"))?;
        // The next keyframe at which a decoder can start with other parameter sets.
        let mut next = None;
        for (i, s) in v.iter().enumerate().filter(|(_, s)| s.key && shown(s) > start) {
            let mut d = vec![0; s.size as usize];
            f.seek(SeekFrom::Start(s.at))?;
            f.read_exact(&mut d)?;
            let mut k = 0;
            while let Some(n) = d.get(k..k + 5).filter(|n| n[4] & 0x1f != 5) {
                k = k.saturating_add(4 + u32::from_be_bytes([n[0], n[1], n[2], n[3]]) as usize);
            }
            if k + 5 <= d.len() {
                next = Some(i);
                break;
            }
        }
        let end = next.map_or(place(b), |i| shown(&v[i]));
        let mut times: Vec<i64> = v.iter().map(shown).filter(|t| (start..end).contains(t)).collect();
        times.sort();
        let sec = |t: i64| (t - self.zero) as f64 / self.scale as f64;
        encode(sec(start), sec(end), step)?;

        let mut g = File::open(step)?;
        let new = index(&mut g)?.1.into_iter().find(|t| t.video).ok_or(bad("no new picture"))?;
        if new.samples.len() != times.len() || new.size != self.size {
            return Err(bad(&format!("{} new pictures, not {}", new.samples.len(), times.len())));
        }
        let new_sets = sets(&new.stsd)?;
        let mut order: Vec<i64> = new.samples.iter().map(shown).collect();
        order.sort();
        let (mut own, mut out, mut dts) = (vec![], vec![], 0u64);
        for (i, s) in new.samples.iter().enumerate() {
            let at = own.len();
            if s.key {
                own.extend_from_slice(&new_sets);
            }
            let data = own.len();
            own.resize(data + s.size as usize, 0);
            g.seek(SeekFrom::Start(s.at))?;
            g.read_exact(&mut own[data..])?;
            // Each new picture gets the time of the old one that it shows.
            let time = times[order.binary_search(&shown(s)).unwrap_or(i)] - start;
            let len = (times.get(i + 1).copied().unwrap_or(end) - times[i]).max(1) as u32;
            out.push(Sample { at: at as u64 | OWN, size: (own.len() - at) as u32, dts, len, shift: (time - dts as i64) as i32, key: s.key, sets: false });
            dts += len as u64;
        }
        // Pictures after the keyframe that are shown before it need the ones that are gone. The new ones show them.
        let mut gone = 0;
        for s in v.iter().skip(next.unwrap_or(v.len())) {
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
        Ok(Some(Track { samples: out, zero: self.zero - start, own, sets: old_sets, ..self.clone() }))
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
        let shown = |s: &Sample| s.dts as i64 + s.shift as i64;
        let start = (a * self.scale as f64).round() as i64 + self.zero;
        // Half a frame of room: the start is on a frame, not a little after it.
        let start = self.samples.iter().map(shown).filter(|t| *t > start - self.samples[0].len as i64 / 2).min().unwrap_or(start);
        let mut early: Vec<i64> = self.samples.iter().map(shown).filter(|t| *t < start).collect();
        early.sort();
        // Files with B frames: the last frames can need one that is shown after the end.
        let end = (b * self.scale as f64).round() as i64 + self.zero;
        let mut late: Vec<i64> = self.samples.iter().map(shown).filter(|t| *t >= end).collect();
        late.sort();
        // New decode times one after the other, and display times that keep the order.
        let mut dts = 0u64;
        for s in &mut self.samples {
            let t = shown(s);
            let at = match early.binary_search(&t) {
                Ok(i) => i as i64,
                Err(_) => early.len() as i64 + late.binary_search(&t).map_or(t - start, |i| end - start + i as i64),
            };
            if t < start || t >= end {
                s.len = 1;
            }
            (s.dts, s.shift) = (dts, (at - dts as i64) as i32);
            dts += s.len as u64;
        }
        self.zero = early.len() as i64 - (a * self.scale as f64).round() as i64;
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
    /// Game, voice and microphone. 0.0 = off, 1.0 = no change.
    pub parts: [f32; 3],
    /// Only the mix goes to the new file.
    pub only_mix: bool,
    pub no_video: bool,
    /// Encode the sound again with this bitrate. 0 = only when it changes.
    pub bitrate: u32,
}

impl Sound {
    pub const SAME: Sound = Sound { gain: 1.0, parts: [1.0; 3], only_mix: false, no_video: false, bitrate: 0 };
}

/// Compares sound tracks: which ones are also inside of another track? Many programs write a mix and its parts,
/// others write only the parts, and nothing in the file tells which.
pub struct Overlap(Vec<Vec<f64>>);

impl Overlap {
    pub fn new(n: usize) -> Overlap {
        Overlap(vec![vec![0.0; n]; n])
    }
    /// The next piece of all tracks. A shorter track is silent at its end.
    pub fn add(&mut self, v: &[Vec<f32>]) {
        for i in 0..v.len() {
            for j in 0..=i {
                let x: f64 = v[i].iter().zip(&v[j]).map(|(a, b)| (a * b) as f64).sum();
                self.0[i][j] += x;
                if i != j {
                    self.0[j][i] += x;
                }
            }
        }
    }
    /// More sound does not change the result: no track is silent, or there is a mix in the file.
    pub fn sure(&self) -> bool {
        let loud = (0..self.0.len()).filter(|i| self.0[*i][*i] >= 1e-6).count();
        loud == self.0.len() || loud > self.needed().len()
    }
    /// The tracks that together are the complete sound, each sound only once.
    pub fn needed(&self) -> Vec<usize> {
        let g = &self.0;
        let quiet = |i: usize| g[i][i] < 1e-6;
        let mut keep: Vec<usize> = (0..g.len()).collect();
        // The quietest first. Of two equal tracks the first one stays.
        let mut order: Vec<usize> = (0..g.len()).rev().filter(|i| !quiet(*i)).collect();
        order.sort_by(|a, b| g[*a][*a].total_cmp(&g[*b][*b]));
        for i in order {
            // How much of track `i` is in the other one? 1 = all of it, 0 = nothing.
            if keep.iter().any(|j| *j != i && g[i][*j] > 0.4 * g[i][i]) {
                keep.retain(|k| *k != i);
            }
        }
        // With a mix in the file, a silent track is one of its parts.
        if keep.len() < g.len() && keep.iter().any(|i| !quiet(*i)) {
            keep.retain(|i| !quiet(*i));
        }
        keep
    }
}

/// Which separate sounds the clip has, and how long one picture is in seconds (0 = not known).
pub fn parts(src: &Path) -> ([bool; 3], f64) {
    let list = File::open(src).and_then(|mut f| index(&mut f)).map_or(vec![], |x| x.1);
    let step = list.iter().find(|t| t.video).map_or(0.0, |t| {
        let mut v: Vec<u64> = t.samples.windows(2).map(|s| s[1].dts.saturating_sub(s[0].dts) as u64).collect();
        v.sort();
        v.get(v.len() / 2).map_or(0.0, |d| *d as f64 / t.scale.max(1) as f64)
    });
    ([0, 1, 2].map(|i| list.iter().any(|t| t.part == Some(i))), step)
}

/// Write one separate sound of a clip from `a` to `b` seconds to its own file. Returns the place of `a` in that file.
pub fn take_part(src: &Path, out: &Path, part: usize, a: f64, b: f64) -> io::Result<f64> {
    let mut f = File::open(src)?;
    let (ftyp, mut tracks) = index(&mut f)?;
    tracks.retain(|t| t.part == Some(part));
    let t = tracks.first_mut().ok_or(bad("no such sound"))?;
    // A little more on both sides: the decoder needs it to start clean.
    let keep: Vec<Sample> = t.samples.iter().filter(|s| t.time(s) > a - 0.2 && t.time(s) < b + 0.1).copied().collect();
    let first = keep.first().ok_or(bad("no sound here"))?.dts as i64;
    // Without an edit list, see `source` in `cut`.
    let start = a - (first - t.zero) as f64 / t.scale as f64;
    (t.samples, t.zero) = (keep, first);
    write(&mut f, out, &ftyp, &tracks[..1], 0.0, b - a + start)?;
    Ok(start)
}

/// Sound for a new track: a file, the second in it where the clip starts, and how loud it is.
#[derive(Clone)]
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

/// The sound of several parts, one after the other. `len` samples from sample `from` of the new clip. `starts` are the first
/// samples of the parts and the end of the last one. `get(part, from, to)` gives the sound of one part, in seconds from its start.
fn joined(starts: &[usize], from: usize, len: usize, get: &mut dyn FnMut(usize, f64, f64) -> io::Result<Vec<f32>>) -> io::Result<Vec<f32>> {
    let mut out = vec![0f32; len * 2];
    for (k, w) in starts.windows(2).enumerate() {
        let (x, y) = (w[0].max(from), w[1].min(from + len));
        if x >= y {
            continue;
        }
        let v = get(k, (x - w[0]) as f64 / RATE as f64, (y - w[0]) as f64 / RATE as f64)?;
        for (i, s) in v.chunks_exact(2).take(y - x).enumerate() {
            let at = x + i;
            let up = if k > 0 { ((at - w[0]) as f32 / FADE as f32).min(1.0) } else { 1.0 };
            let down = ((w[1] - at) as f32 / FADE as f32).min(1.0);
            let o = (at - from) * 2;
            out[o] = s[0] * up * down;
            out[o + 1] = s[1] * up * down;
        }
    }
    Ok(out)
}

/// The same picture track again and again, each time with another part: one track with all of them.
fn chain(list: Vec<Track>) -> Track {
    let mut list = list.into_iter();
    let mut all = list.next().unwrap();
    let mut dts = all.samples.iter().map(|s| s.len as u64).sum::<u64>();
    for mut t in list {
        // The part before can end with other parameter sets, see `clean_start`.
        if t.samples[0].at & OWN == 0 && !t.samples[0].sets && t.stsd.get(20..24) == Some(b"avc1") {
            if let Ok(x) = sets(&t.stsd) {
                t.samples[0].sets = true;
                t.samples[0].size += x.len() as u32;
                all.sets = x;
            }
        }
        if !t.sets.is_empty() {
            all.sets = t.sets;
        }
        let room = all.own.len() as u64;
        all.own.extend(t.own);
        for mut s in t.samples {
            if s.at & OWN != 0 {
                s.at += room;
            }
            s.dts = dts;
            dts += s.len as u64;
            all.samples.push(s);
        }
    }
    all
}

/// The picture track from `a` to `b` seconds of the file. Also its start, the time of its first picture, its end, and see
/// `Joint::test`.
/// `late`: how much later the player shows the pictures.
fn picture(f: &mut File, v: &Track, (a, b): (f64, f64), late: f64, out: &Path, how: &Sound, encode: Encode) -> io::Result<(Track, (f64, f64), f64, f64)> {
    // The keyframe before the start. The data starts there.
    let first = v.samples.iter().rposition(|s| s.key && v.time(s) <= a + 0.001).or_else(|| v.samples.iter().position(|s| s.key)).ok_or(bad("no keyframe"))?;
    let from = v.time(&v.samples[first]);
    let a = a.max(from);
    let last = v.samples.iter().rposition(|s| v.time(s) < b - 0.001).filter(|l| *l > first).ok_or(bad("nothing to cut"))?;
    let b = v.samples[first..=last].iter().map(|s| v.time(s) + s.len as f64 / v.scale as f64).fold(0.0, f64::max).min(b);
    if a >= b {
        return Err(bad("a part after the end"));
    }

    let test = v.samples[first..=last].iter().filter(|s| s.key).map(|s| v.time(s) - a).filter(|t| *t >= 0.0).min_by(|x, y| (x - (b - a) / 2.0).abs().total_cmp(&(y - (b - a) / 2.0).abs())).unwrap_or(0.0);
    let half = v.samples[first].len as f64 / v.scale as f64 / 2.0;
    let real = v.samples[first..=last].iter().map(|s| v.time(s)).filter(|t| *t > a - half).fold(f64::MAX, f64::min).max(from);
    let mut t = v.clone();
    let step = Steps(vec![out.with_extension("openclip-start.mp4")]);
    let clean = if how.no_video { Ok(None) } else { t.clean_start(f, (first, last), a, b, &step.0[0], &|x, y, p| encode(x + late, y + late, p)) };
    if let Err(e) = &clean {
        #[cfg(test)]
        println!("no clean start: {e}");
        crate::log::note(format!("The pictures before the start of a cut stay in the file: {e}"));
    }
    if let Ok(Some(n)) = clean {
        t = n;
        let first = t.time(&t.samples[0]);
        t.hide_outside(first, b);
    } else {
        t.samples = t.samples[first..=last].to_vec();
        t.hide_outside(a, b);
    }
    Ok((t, (a, real), b, test))
}

/// Write these parts of `src` (from and to, in seconds) one after the other to `out`.
/// `player(time)` gets the time of the first picture of the file. It returns how much later the player shows it.
/// The parts are in times of the player, so each one starts at the picture that the user sees.
/// `pcm(file, from, to)` gives a part of the complete sound of a file as 48 kHz stereo. Called only for a changed sound.
/// `encode` works with times of the player too. After an error the pictures before the start stay in the file, hidden.
pub fn cut(src: &Path, out: &Path, parts: &[(f64, f64)], how: &Sound, player: &dyn Fn(f64) -> f64, pcm: &dyn Fn(&Path, f64, f64) -> io::Result<Vec<f32>>, encode: Encode) -> io::Result<Vec<Joint>> {
    let mut f = File::open(src)?;
    let (ftyp, mut tracks) = index(&mut f)?;
    // Of several pictures the first one stays: Windows plays that one too.
    let mut one = false;
    tracks.retain(|t| !t.video || !std::mem::replace(&mut one, true));
    let video = tracks.iter().position(|t| t.video).ok_or(bad("no video"))?;

    let v = tracks[video].clone();
    let late = player(v.time(&v.samples[0]));
    // The picture of each part, and where it starts and ends in the old clip.
    let mut pictures = vec![];
    let many = parts.len() > 1;
    let mut joints: Vec<Joint> = vec![];
    let mut range = vec![];
    let mut now = 0.0;
    for (old, end) in parts {
        let (t, (a, real), b, test) = picture(&mut f, &v, (old - late, end - late), late, out, how, encode)?;
        // The pictures say how long a part is, and its sound follows them.
        let (old, test) = if many { (real + late, (test - (real - a)).max(0.0)) } else { (*old, test) };
        let (a, len) = if many { (real, t.samples.iter().map(|s| s.len as u64).sum::<u64>() as f64 / t.scale as f64) } else { (a, b - a) };
        joints.push(Joint { old, new: now, test });
        range.push((a, len));
        now += len;
        pictures.push(t);
    }
    if pictures.is_empty() {
        return Err(bad("no parts"));
    }
    tracks[video] = chain(pictures);
    if many {
        // Second 0 of the new clip is its first picture.
        tracks[video].zero = 0;
    }
    // From the start of the first part to the end of the last one.
    let (a, b) = (range[0].0, range.iter().map(|r| r.0 + r.1).fold(0.0, f64::max));
    let starts: Vec<usize> = (0..=range.len()).map(|i| (range[..i].iter().map(|r| r.1).sum::<f64>() * RATE as f64).round() as usize).collect();
    for t in tracks.iter_mut().filter(|t| !t.video && !t.foreign()) {
        // One more frame at the start: the decoder needs it to start clean.
        let room = 1.5 * t.samples[0].len as f64 / t.scale as f64;
        let keep: Vec<Sample> = t.samples.iter().filter(|s| t.time(s) > a - room && t.time(s) < b).copied().collect();
        t.samples = keep;
    }
    tracks.retain(|t| !t.samples.is_empty());
    // Sound that cannot go into the new file as it is: Windows decodes the complete sound, and it becomes one track.
    let foreign = tracks.iter().any(|t| t.foreign());
    if foreign {
        let mut one = false;
        tracks.retain(|t| t.video || !std::mem::replace(&mut one, true));
    }
    let mut steps = Steps(vec![]);
    let mut source = |t: &Track, level: f32| -> io::Result<Source> {
        if foreign {
            return Ok(Source { file: src.to_path_buf(), start: a + late, level });
        }
        // Windows has its own order of the tracks. A file with one track leaves no doubt.
        // Windows also moves the sound in the wrong direction for an edit list. So this file starts with its first
        // sample and has no list, and `start` is the place of `a` in it.
        let start = ((a - (t.samples[0].dts as i64 - t.zero) as f64 / t.scale as f64) * RATE as f64).round() / RATE as f64;
        let mut t = t.clone();
        t.zero = t.samples[0].dts as i64;
        let file = out.with_extension(format!("openclip-sound{}", steps.0.len()));
        steps.0.push(file.clone());
        write(&mut f, &file, &ftyp, std::slice::from_ref(&t), 0.0, b - a + start)?;
        Ok(Source { file, start, level })
    };
    // A block of the new sound. A long recording has too much sound for the RAM.
    let total = if many { now } else { b - a };
    let read = |from: &[Source], x: f64, y: f64| -> io::Result<Vec<f32>> {
        let mut sum: Vec<f32> = vec![];
        for s in from {
            let v = if many {
                let (x, y) = ((x * RATE as f64).round() as usize, (y * RATE as f64).round() as usize);
                joined(&starts, x, y - x, &mut |k, x, y| {
                    let at = s.start + range[k].0 - a;
                    pcm(&s.file, at + x, at + y)
                })?
            } else {
                pcm(&s.file, s.start + x, s.start + y)?
            };
            sum.resize(sum.len().max(v.len()), 0.0);
            sum.iter_mut().zip(v).for_each(|(o, x)| *o += x * s.level);
        }
        Ok(sum)
    };
    // Second 0 of the new clip, in the times of the tracks.
    let start = if many { 0.0 } else { a };
    // Other levels for the parts: the mix is made again from them.
    let mut mix: Option<Vec<Source>> = None;
    if tracks.iter().any(|t| t.part.map_or(false, |p| how.parts[p] != 1.0)) {
        mix = Some(tracks.iter().filter_map(|t| t.part.map(|p| (t, how.parts[p]))).filter(|x| x.1 > 0.0).map(|(t, l)| source(t, l)).collect::<io::Result<_>>()?);
    }
    // Another program wrote several tracks, and only one can stay: it gets the complete sound.
    if how.only_mix && tracks.iter().filter(|t| !t.video && t.part.is_none()).count() > 1 {
        let all = tracks.iter().filter(|t| !t.video && t.part.is_none()).map(|t| source(t, 1.0)).collect::<io::Result<Vec<_>>>()?;
        let mut same = Overlap::new(all.len());
        let mut at = 0.0;
        while at < total {
            let to = (at + 30.0).min(total);
            same.add(&all.iter().map(|s| read(std::slice::from_ref(s), at, to)).collect::<io::Result<Vec<_>>>()?);
            at = to;
        }
        let need = same.needed();
        if need.len() > 1 {
            mix = Some(all.into_iter().enumerate().filter(|x| need.contains(&x.0)).map(|x| x.1).collect());
        }
        let mut nr = 0;
        tracks.retain(|t| t.video || t.part.is_some() || { nr += 1; nr - 1 == need[0] });
    }
    tracks.retain(|t| t.part.map_or(true, |p| how.parts[p] > 0.0 && !how.only_mix));
    // One part alone is the same as the mix.
    if tracks.iter().filter(|t| t.part.is_some()).count() < 2 {
        tracks.retain(|t| t.part.is_none());
    }
    for t in tracks.iter_mut().filter(|t| !t.video) {
        let gain = how.gain * t.part.map_or(1.0, |p| how.parts[p]);
        // Only the mix of OpenClip is made again. It is the only track that is not a part.
        let from = match (&mix, t.part) {
            (Some(m), None) => m.clone(),
            // Frames of sound do not end where a part ends, so the sound of several parts is encoded again.
            _ if gain != 1.0 || how.bitrate > 0 || foreign || many => vec![source(t, 1.0)?],
            _ => continue,
        };
        own_sound(t, &mut |x, y| read(&from, x, y), total, gain, start, how.bitrate)?;
    }
    if how.no_video {
        tracks.retain(|t| !t.video);
        if tracks.is_empty() {
            return Err(bad("no sound"));
        }
    }
    // Windows reads an edit list that starts inside of the sound in the wrong direction: the sound comes late.
    // So the sound starts with the first complete frame, and up to 21 ms before it are silent.
    for t in tracks.iter_mut().filter(|t| !t.video && t.own.is_empty()) {
        let from = (a * t.scale as f64).round() as i64 + t.zero;
        let keep: Vec<Sample> = t.samples.iter().filter(|s| s.dts as i64 >= from).copied().collect();
        if !keep.is_empty() {
            t.samples = keep;
        }
    }
    write(&mut f, out, &ftyp, &tracks, start, start + total)?;
    Ok(joints)
}

/// One file from the picture of `video` and the first sound track of `sound`.
pub fn join(video: &Path, sound: Option<&Path>, out: &Path) -> io::Result<()> {
    let mut f = File::open(video)?;
    let (ftyp, mut tracks) = index(&mut f)?;
    tracks.retain(|t| t.video);
    let v = tracks.first().ok_or(bad("no video"))?;
    let end = v.samples.iter().map(|s| v.time(s) + s.len as f64 / v.scale as f64).fold(0.0, f64::max);
    if let Some(p) = sound {
        let mut s = File::open(p)?;
        if let Some(mut t) = index(&mut s)?.1.into_iter().find(|t| !t.video) {
            let mut data = vec![];
            for x in &mut t.samples {
                s.seek(SeekFrom::Start(x.at))?;
                x.at = data.len() as u64 | OWN;
                let n = data.len() + x.size as usize;
                data.resize(n, 0);
                s.read_exact(&mut data[n - x.size as usize..])?;
            }
            t.samples.retain(|x| (x.dts as i64 - t.zero) as f64 / (t.scale as f64) < end);
            t.own = data;
            tracks.push(t);
        }
    }
    tracks.retain(|t| !t.samples.is_empty());
    write(&mut f, out, &ftyp, &tracks, 0.0, end)
}

/// OpenClip wrote this file: its picture track has that name.
pub fn is_ours(src: &Path) -> bool {
    let read = || index(&mut File::open(src)?);
    read().map_or(false, |(_, t)| t.iter().any(|t| t.video && t.hdlr.windows(9).any(|w| w == b"OpenClip\0")))
}

/// Are there pictures in the file that no player shows? See the top of this file. `start`: only those before the first
/// one that the player shows. After the end there can be up to three.
pub fn hides(src: &Path, start: bool) -> bool {
    let read = || index(&mut File::open(src)?);
    let most = if start { 1 } else { usize::MAX };
    read().map_or(false, |(_, t)| t.iter().any(|t| t.video && t.samples.iter().take(most).any(|s| (s.len as f64 / t.scale as f64) < 0.0005)))
}

/// Is the picture H.264?
pub fn is_h264(src: &Path) -> bool {
    File::open(src).and_then(|mut f| index(&mut f)).map_or(false, |x| x.1.iter().any(|t| t.video && t.stsd.get(20..24) == Some(b"avc1")))
}

/// Replace the sound of a track by newly encoded sound that starts at second `from`.
/// `read(x, y)` gives the sound between these seconds, and `len` is the length of all of it.
fn own_sound(t: &mut Track, read: &mut dyn FnMut(f64, f64) -> io::Result<Vec<f32>>, len: f64, gain: f32, from: f64, bitrate: u32) -> io::Result<()> {
    let bitrate = if bitrate > 0 { bitrate } else { crate::audio::AAC_BITRATE };
    let fail = |e: windows::core::Error| bad(&e.message());
    let mut aac = Aac::with(bitrate).map_err(fail)?;
    let mut data = vec![];
    let mut sizes = vec![];
    let mut put = |f: &[u8]| {
        sizes.push(f.len() as u32);
        data.extend_from_slice(f);
    };
    let n = FRAME as usize * 2;
    let mut block = vec![0i16; n];
    // About 30 s at a time.
    const MANY: usize = 1400;
    let count = ((len * RATE as f64) as usize * 2).div_ceil(n);
    let mut pcm = vec![];
    // Two more blocks: the encoder gives its last frames only after new input.
    for i in 0..count + 2 {
        if i % MANY == 0 {
            let at = |i: usize| (i as f64 * FRAME as f64 / RATE as f64).min(len);
            pcm = if i < count { read(at(i), at(i + MANY))? } else { vec![] };
        }
        block.fill(0);
        for (o, x) in block.iter_mut().zip(pcm.get(i % MANY * n..).unwrap_or(&[])) {
            *o = (louder(*x, gain) * 32767.0) as i16;
        }
        aac.encode(&block, &mut put).map_err(fail)?;
    }
    let mut at = 0;
    t.samples = sizes.iter().enumerate().map(|(i, s)| {
        at += *s as u64;
        Sample { at: (at - *s as u64) | OWN, size: *s, dts: i as u64 * FRAME as u64, len: FRAME as u32, shift: 0, key: true, sets: false }
    }).collect();
    t.samples.truncate(count + 1);
    t.scale = RATE as u32;
    t.zero = crate::audio::AAC_DELAY - (from * RATE as f64) as i64;
    t.stsd.clear();
    bx(&mut t.stsd, b"stsd", |m| {
        u32b(m, 0);
        u32b(m, 1);
        mp4a(m, bitrate);
    });
    t.own = data;
    Ok(())
}

/// Samples of one track that lie together in the new file.
struct Part {
    track: usize,
    first: usize,
    count: usize,
    at: u64,
}

/// The time scale of the clip: fine enough for the edit lists.
const MOVIE: u32 = 48000;

fn write(f: &mut File, out: &Path, ftyp: &[u8], tracks: &[Track], a: f64, b: f64) -> io::Result<()> {
    // The tracks alternate in parts of about 0.5 s.
    let mut parts: Vec<Part> = vec![];
    let mut next = vec![0usize; tracks.len()];
    let mut end = a.min(tracks.iter().map(|t| t.time(&t.samples[0])).fold(f64::MAX, f64::min)) + 0.5;
    while next.iter().zip(tracks).any(|(n, t)| *n < t.samples.len()) {
        for (i, t) in tracks.iter().enumerate() {
            let first = next[i];
            while next[i] < t.samples.len() && (t.samples[next[i]].dts as i64 - t.zero) as f64 / t.scale as f64 <= end {
                next[i] += 1;
            }
            if next[i] > first {
                parts.push(Part { track: i, first, count: next[i] - first, at: 0 });
            }
        }
        end += 0.5;
    }
    let data: u64 = tracks.iter().flat_map(|t| &t.samples).map(|s| s.size as u64).sum();
    let mut head = ftyp.to_vec();
    let long = data > 0xf000_0000;
    // The size of the index does not depend on the places in it.
    let start = (head.len() + moov(tracks, &parts, a, b, long).len() + if long { 16 } else { 8 }) as u64;
    let mut at = start;
    for p in &mut parts {
        p.at = at;
        at += tracks[p.track].samples[p.first..p.first + p.count].iter().map(|s| s.size as u64).sum::<u64>();
    }
    head.extend(moov(tracks, &parts, a, b, long));
    if long {
        u32b(&mut head, 1);
        head.extend_from_slice(b"mdat");
        head.extend_from_slice(&(data + 16).to_be_bytes());
    } else {
        u32b(&mut head, data as u32 + 8);
        head.extend_from_slice(b"mdat");
    }
    let mut w = BufWriter::with_capacity(1 << 20, File::create(out)?);
    w.write_all(&head)?;
    let mut buf = vec![];
    for p in &parts {
        let t = &tracks[p.track];
        let s = &t.samples[p.first..p.first + p.count];
        let mut i = 0;
        while i < s.len() {
            // Read what lies together in one step.
            let (from, mut n) = (s[i].at, s[i].size as u64);
            if s[i].sets {
                w.write_all(&t.sets)?;
                n -= t.sets.len() as u64;
            }
            i += 1;
            while i < s.len() && !s[i].sets && s[i].at == from + n && n < 1 << 26 {
                n += s[i].size as u64;
                i += 1;
            }
            if from & OWN != 0 {
                let from = (from ^ OWN) as usize;
                w.write_all(&t.own[from..from + n as usize])?;
            } else {
                buf.resize(n as usize, 0);
                f.seek(SeekFrom::Start(from))?;
                f.read_exact(&mut buf)?;
                w.write_all(&buf)?;
            }
        }
    }
    w.flush()?;
    w.get_ref().sync_all()
}

/// Equal values one after the other, as (count, value).
fn runs(v: impl Iterator<Item = u32>) -> Vec<(u32, u32)> {
    let mut r: Vec<(u32, u32)> = vec![];
    for x in v {
        match r.last_mut() {
            Some(l) if l.1 == x => l.0 += 1,
            _ => r.push((1, x)),
        }
    }
    r
}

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

fn moov(tracks: &[Track], parts: &[Part], a: f64, b: f64, long: bool) -> Vec<u8> {
    let len = ((b - a) * MOVIE as f64) as u32;
    let mut m = vec![];
    bx(&mut m, b"moov", |m| {
        bx(m, b"mvhd", |m| {
            zeros(m, 12);
            u32b(m, MOVIE);
            u32b(m, len);
            u32b(m, 0x10000);
            u16b(m, 0x0100);
            zeros(m, 10);
            MATRIX.iter().for_each(|x| u32b(m, *x));
            zeros(m, 24);
            u32b(m, tracks.len() as u32 + 1);
        });
        for (i, t) in tracks.iter().enumerate() {
            let s = &t.samples;
            let first = s[0].dts;
            // Seconds from the start of the cut to the first sound of this track: silence.
            let place = (a * t.scale as f64).round() as i64 + t.zero - first as i64;
            let gap = if place < 0 { ((-place) as f64 * MOVIE as f64 / t.scale as f64) as u32 } else { 0 };
            let total = s.last().unwrap().dts + s.last().unwrap().len as u64 - first;
            bx(m, b"trak", |m| {
                bx(m, b"tkhd", |m| {
                    // A part is off, but not when it is alone in the file.
                    u32b(m, if t.part.is_some() && tracks.len() > 1 { 2 } else { 3 });
                    zeros(m, 8);
                    u32b(m, i as u32 + 1);
                    u32b(m, 0);
                    u32b(m, len);
                    zeros(m, 10);
                    u16b(m, !t.video as u16);
                    u16b(m, if t.video { 0 } else { 0x0100 });
                    u16b(m, 0);
                    t.tkhd_matrix.iter().for_each(|x| u32b(m, *x));
                    u32b(m, t.size.0);
                    u32b(m, t.size.1);
                });
                if !t.video { bx(m, b"edts", |m| {
                    bx(m, b"elst", |m| {
                        u32b(m, 0);
                        u32b(m, 1 + (gap > 0) as u32);
                        if gap > 0 {
                            u32b(m, gap);
                            u32b(m, u32::MAX);
                            u32b(m, 0x10000);
                        }
                        u32b(m, len.saturating_sub(gap));
                        u32b(m, place.max(0) as u32);
                        u32b(m, 0x10000);
                    });
                }) }
                bx(m, b"mdia", |m| {
                    bx(m, b"mdhd", |m| {
                        zeros(m, 12);
                        u32b(m, t.scale);
                        u32b(m, total as u32);
                        u16b(m, 0x55c4); // language: undetermined
                        u16b(m, 0);
                    });
                    m.extend_from_slice(&t.hdlr);
                    bx(m, b"minf", |m| {
                        m.extend_from_slice(&t.head);
                        crate::mp4::dinf(m);
                        bx(m, b"stbl", |m| {
                            m.extend_from_slice(&t.stsd);
                            table(m, b"stts", 0, &runs(s.iter().map(|x| x.len)));
                            if s.iter().any(|x| x.shift != 0) {
                                table(m, b"ctts", s.iter().any(|x| x.shift < 0) as u32, &runs(s.iter().map(|x| x.shift as u32)));
                            }
                            if s.iter().any(|x| !x.key) {
                                bx(m, b"stss", |m| {
                                    u32b(m, 0);
                                    u32b(m, s.iter().filter(|x| x.key).count() as u32);
                                    s.iter().enumerate().filter(|x| x.1.key).for_each(|x| u32b(m, x.0 as u32 + 1));
                                });
                            }
                            let mine: Vec<&Part> = parts.iter().filter(|p| p.track == i).collect();
                            bx(m, b"stsc", |m| {
                                let mut l: Vec<(u32, u32)> = vec![];
                                for (k, p) in mine.iter().enumerate() {
                                    if l.last().map_or(true, |x| x.1 != p.count as u32) {
                                        l.push((k as u32 + 1, p.count as u32));
                                    }
                                }
                                u32b(m, 0);
                                u32b(m, l.len() as u32);
                                for (k, n) in l {
                                    u32b(m, k);
                                    u32b(m, n);
                                    u32b(m, 1);
                                }
                            });
                            bx(m, b"stsz", |m| {
                                zeros(m, 8);
                                u32b(m, s.len() as u32);
                                s.iter().for_each(|x| u32b(m, x.size));
                            });
                            bx(m, if long { b"co64" } else { b"stco" }, |m| {
                                u32b(m, 0);
                                u32b(m, mine.len() as u32);
                                for p in &mine {
                                    if long {
                                        m.extend_from_slice(&p.at.to_be_bytes());
                                    } else {
                                        u32b(m, p.at as u32);
                                    }
                                }
                            });
                        });
                    });
                });
            });
        }
    });
    m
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
    use crate::audio::{Coder, AAC_BITRATE, PARTS};
    use crate::mp4::{self, AudioInfo, Frame, VideoInfo};

    /// A tone for each part of the sound.
    pub const TONES: [f32; 3] = [440.0, 1000.0, 3000.0];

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
            AudioInfo { frames, lead_ms: 0, bitrate: AAC_BITRATE, name: if t == 0 { "OpenClip" } else { PARTS[t - 1] } }
        }).collect();
        mp4::write(out, &VideoInfo { width: v.size.0 >> 16, height: v.size.1 >> 16, fps, sps, pps, pps2: None }, &frames, &sound).unwrap();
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
        let sound = |name: &'static str| {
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
            AudioInfo { frames, lead_ms: 7, bitrate: AAC_BITRATE, name }
        };
        let clip = |p: &Path, fps: u32, count: u64, names: &[&'static str]| {
            let sps = [0x67, 0x64, 0x00, 0x2a, 0xac, 0x2b, 0x40, 0x3c, 0x01, 0x13, 0xf2, fps as u8];
            let frames: Vec<Frame> = (0..count).map(|i| Frame { data: vec![0, 0, 0, 1, 0x65].into(), key: i % 30 == 0, index: i }).collect();
            mp4::write(p, &VideoInfo { width: 1920, height: 1080, fps, sps: &sps, pps: &[0x68, 0xee, 0x3c, 0x80], pps2: None }, &frames, &names.iter().map(|n| sound(n)).collect::<Vec<_>>()).unwrap();
        };
        let (a, b, out) = (file("a.mp4"), file("b.mp4"), file("cut.mp4"));
        clip(&a, 60, 120, &["OpenClip"]);
        clip(&b, 50, 101, &["OpenClip", PARTS[0], PARTS[2]]);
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

    /// A clip with more than 4 GB: each sample has its right place. Only the index, without the data.
    #[test]
    fn large_clips() {
        let store = crate::ring::Store::new().unwrap();
        let sps = [0x67, 0x64, 0x00, 0x2a, 0xac, 0x2b, 0x40, 0x3c, 0x01, 0x13, 0xf2, 60];
        for size in [10_000_000, 30_000_000] {
            let frames: Vec<Frame> = (0..200).map(|i| Frame { data: crate::ring::large(&store, size), key: i % 30 == 0, index: i }).collect();
            let sound = AudioInfo { frames: (0..150).map(|_| vec![1u8; 9].into()).collect(), lead_ms: 0, bitrate: AAC_BITRATE, name: "OpenClip" };
            let (head, data) = mp4::header(&VideoInfo { width: 640, height: 360, fps: 60, sps: &sps, pps: &[0x68, 0xee, 0x3c, 0x80], pps2: None }, &frames, &[sound]);
            assert_eq!(data, 200 * size as u64 + 150 * 9);
            let end = head.len() as u64 + data;
            let moov = need(&head, b"moov").unwrap();
            let mut all: Vec<(u64, u64)> = boxes(moov).iter().filter(|b| b.0 == *b"trak").flat_map(|t| track(t.2, 1000, end).unwrap().unwrap().samples).map(|s| (s.at, s.at + s.size as u64)).collect();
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
        let sound = |name| AudioInfo { frames: (0..70).map(|_| vec![1u8; 9].into()).collect(), lead_ms: 0, bitrate: AAC_BITRATE, name };
        mp4::write(&good, &VideoInfo { width: 640, height: 360, fps: 60, sps: &sps, pps: &[0x68, 0xee, 0x3c, 0x80], pps2: None }, &frames, &[sound("OpenClip"), sound(PARTS[0]), sound(PARTS[1])]).unwrap();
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
        let mut t = Track { video: true, part: None, scale: 60000, size: (0, 0), hdlr: vec![], head: vec![], stsd: vec![], tkhd_matrix: MATRIX, samples, zero: 2000, own: vec![], sets: vec![] };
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
