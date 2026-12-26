//! Minimal MP4 writer: one H.264 video track and up to four AAC audio tracks.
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
fn start_code(src: &[u8], from: usize) -> Option<usize> {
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

/// Convert one H.264 access unit from Annex B (start codes) to MP4 form.
/// SPS and PPS go to `sps`/`pps` and not to `out`. Returns true for a keyframe.
pub fn annexb_to_avcc(src: &[u8], out: &mut Vec<u8>, sps: &mut Vec<u8>, pps: &mut Vec<u8>) -> bool {
    let mut key = false;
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

pub fn bx(out: &mut Vec<u8>, name: &[u8; 4], f: impl FnOnce(&mut Vec<u8>)) {
    let s = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(name);
    f(out);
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

pub const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

pub struct VideoInfo<'a> {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub sps: &'a [u8],
    pub pps: &'a [u8],
    /// A second picture parameter set, for the repeat frames (see h264.rs).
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

/// A run of samples of one track that lie together in the file.
struct Chunk {
    /// 0 = video, then the sound tracks.
    track: usize,
    first: usize,
    count: usize,
    offset: u64,
}

/// Video and audio alternate in the file, in parts of about 0.5 s.
fn layout(vframes: &[Frame], audio: &[AudioInfo], fps: u32, data_start: u64) -> Vec<Chunk> {
    let v_chunk = (fps as usize / 2).max(1);
    let mut chunks = Vec::new();
    let mut next = vec![0usize; audio.len() + 1];
    let mut offset = data_start;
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

/// The tables that tell the player where each sample is.
fn sample_tables(m: &mut Vec<u8>, chunks: &[Chunk], track: usize, sizes: &mut dyn Iterator<Item = u32>, count: u32, long: bool) {
    let mine: Vec<&Chunk> = chunks.iter().filter(|c| c.track == track).collect();
    bx(m, b"stsc", |m| {
        u32b(m, 0);
        let per = mine.first().map_or(0, |c| c.count) as u32;
        let last = mine.last().map_or(0, |c| c.count) as u32;
        let two = mine.len() > 1 && last != per;
        u32b(m, if two { 2 } else { 1 });
        u32b(m, 1);
        u32b(m, per);
        u32b(m, 1);
        if two {
            u32b(m, mine.len() as u32);
            u32b(m, last);
            u32b(m, 1);
        }
    });
    bx(m, b"stsz", |m| {
        u32b(m, 0);
        u32b(m, 0);
        u32b(m, count);
        for s in sizes {
            u32b(m, s);
        }
    });
    bx(m, if long { b"co64" } else { b"stco" }, |m| {
        u32b(m, 0);
        u32b(m, mine.len() as u32);
        for c in &mine {
            if long {
                m.extend_from_slice(&c.offset.to_be_bytes());
            } else {
                u32b(m, c.offset as u32);
            }
        }
    });
}

pub fn dinf(m: &mut Vec<u8>) {
    bx(m, b"dinf", |m| {
        bx(m, b"dref", |m| {
            u32b(m, 0);
            u32b(m, 1);
            bx(m, b"url ", |m| u32b(m, 1));
        });
    });
}

pub fn tkhd(m: &mut Vec<u8>, id: u32, group: u16, duration_ms: u32, volume: u16, width: u32, height: u32) {
    bx(m, b"tkhd", |m| {
        // In the movie. Only the picture and the mix are on: players must not play the parts too.
        u32b(m, if id <= 2 { 3 } else { 2 });
        u32b(m, 0);
        u32b(m, 0);
        u32b(m, id);
        u32b(m, 0);
        u32b(m, duration_ms);
        zeros(m, 8);
        u16b(m, 0);
        u16b(m, group);
        u16b(m, volume);
        u16b(m, 0);
        for x in MATRIX {
            u32b(m, x);
        }
        u32b(m, width << 16);
        u32b(m, height << 16);
    });
}

pub fn mdhd_hdlr(m: &mut Vec<u8>, timescale: u32, duration: u32, kind: &[u8; 4], name: &str) {
    bx(m, b"mdhd", |m| {
        u32b(m, 0);
        u32b(m, 0);
        u32b(m, 0);
        u32b(m, timescale);
        u32b(m, duration);
        u16b(m, 0x55c4); // language: undetermined
        u16b(m, 0);
    });
    bx(m, b"hdlr", |m| {
        u32b(m, 0);
        u32b(m, 0);
        m.extend_from_slice(kind);
        zeros(m, 12);
        m.extend_from_slice(name.as_bytes());
        m.push(0);
    });
}

/// The header of a sound track: AAC-LC, 48 kHz, stereo.
pub fn mp4a(m: &mut Vec<u8>, bitrate: u32) {
    bx(m, b"mp4a", |m| {
        zeros(m, 6);
        u16b(m, 1); // data reference index
        zeros(m, 8);
        u16b(m, 2); // channels
        u16b(m, 16);
        u32b(m, 0);
        u32b(m, A_RATE << 16);
        bx(m, b"esds", |m| {
            u32b(m, 0);
            m.extend_from_slice(&[0x03, 25, 0, 0, 0]); // ES descriptor
            m.extend_from_slice(&[0x04, 17, 0x40, 0x15, 0, 0, 0]); // AAC, audio stream
            u32b(m, bitrate);
            u32b(m, bitrate);
            m.extend_from_slice(&[0x05, 2, 0x11, 0x90]); // AAC-LC, 48 kHz, stereo
            m.extend_from_slice(&[0x06, 1, 0x02]);
        });
    });
}

/// The header of the video track: H.264.
pub fn avc1(m: &mut Vec<u8>, v: &VideoInfo) {
    bx(m, b"avc1", |m| {
        zeros(m, 6);
        u16b(m, 1); // data reference index
        zeros(m, 16);
        u16b(m, v.width as u16);
        u16b(m, v.height as u16);
        u32b(m, 0x0048_0000); // 72 dpi
        u32b(m, 0x0048_0000);
        u32b(m, 0);
        u16b(m, 1); // frames per sample
        zeros(m, 32); // compressor name
        u16b(m, 0x0018);
        u16b(m, 0xffff);
        bx(m, b"avcC", |m| {
            m.push(1);
            m.push(v.sps[1]);
            m.push(v.sps[2]);
            m.push(v.sps[3]);
            m.push(0xff); // 4-byte NAL lengths
            m.push(0xe1); // 1 SPS
            u16b(m, v.sps.len() as u16);
            m.extend_from_slice(v.sps);
            m.push(if v.pps2.is_some() { 2 } else { 1 });
            u16b(m, v.pps.len() as u16);
            m.extend_from_slice(v.pps);
            if let Some(p) = v.pps2 {
                u16b(m, p.len() as u16);
                m.extend_from_slice(p);
            }
        });
    });
}

fn build_moov(v: &VideoInfo, frames: &[Frame], audio: &[AudioInfo], data_start: u64, long: bool) -> Vec<u8> {
    let count = frames.len() as u32;
    // Frame numbers follow the real clock. A missing number means the frame before it stays longer.
    let span = (frames[frames.len() - 1].index - frames[0].index + 1) as u32;
    let duration_ms = (span as u64 * 1000 / v.fps as u64) as u32;
    let chunks = layout(frames, audio, v.fps, data_start);
    let mut m = Vec::with_capacity(4096 + (frames.len() + audio.iter().map(|a| a.frames.len()).sum::<usize>()) * 4);
    bx(&mut m, b"moov", |m| {
        bx(m, b"mvhd", |m| {
            u32b(m, 0);
            u32b(m, 0);
            u32b(m, 0);
            u32b(m, 1000);
            u32b(m, duration_ms);
            u32b(m, 0x10000); // rate 1.0
            u16b(m, 0x0100); // volume 1.0
            zeros(m, 10);
            for x in MATRIX {
                u32b(m, x);
            }
            zeros(m, 24);
            u32b(m, audio.len() as u32 + 2); // next track id
        });
        bx(m, b"trak", |m| {
            tkhd(m, 1, 0, duration_ms, 0, v.width, v.height);
            bx(m, b"mdia", |m| {
                mdhd_hdlr(m, v.fps * 1000, span * 1000, b"vide", "OpenClip");
                bx(m, b"minf", |m| {
                    bx(m, b"vmhd", |m| {
                        u32b(m, 1);
                        zeros(m, 8);
                    });
                    dinf(m);
                    bx(m, b"stbl", |m| {
                        bx(m, b"stsd", |m| {
                            u32b(m, 0);
                            u32b(m, 1);
                            avc1(m, v);
                        });
                        // Frame lengths. With no missing frame this is one entry: constant frame rate.
                        bx(m, b"stts", |m| {
                            u32b(m, 0);
                            let mut runs: Vec<(u32, u32)> = Vec::new();
                            for i in 0..frames.len() {
                                let len = match frames.get(i + 1) {
                                    Some(next) => (next.index - frames[i].index) as u32,
                                    None => 1,
                                };
                                match runs.last_mut() {
                                    Some(r) if r.1 == len => r.0 += 1,
                                    _ => runs.push((1, len)),
                                }
                            }
                            u32b(m, runs.len() as u32);
                            for (n, len) in runs {
                                u32b(m, n);
                                u32b(m, len * 1000);
                            }
                        });
                        bx(m, b"stss", |m| {
                            u32b(m, 0);
                            let keys: Vec<u32> =
                                frames.iter().enumerate().filter(|(_, f)| f.key).map(|(i, _)| i as u32 + 1).collect();
                            u32b(m, keys.len() as u32);
                            for k in keys {
                                u32b(m, k);
                            }
                        });
                        sample_tables(m, &chunks, 0, &mut frames.iter().map(|f| f.data.len() as u32), count, long);
                    });
                });
            });
        });
        // The mix is the first one in `audio`, but the last one in the file. Windows plays the last track, whatever
        // the flags say. Browsers, Discord and ffmpeg look at the flags. So all of them play the mix.
        for (i, a) in audio.iter().enumerate().skip(1).chain(audio.iter().enumerate().take(1)) {
        let a_count = a.frames.len() as u32;
        let a_samples = a_count * A_FRAME;
        let playable_ms = (a_samples as u64 * 1000 / A_RATE as u64) as u32;
        let a_ms = playable_ms.min(duration_ms.saturating_sub(a.lead_ms));
        bx(m, b"trak", |m| {
            tkhd(m, i as u32 + 2, 1, a.lead_ms + a_ms, 0x0100, 0, 0);
            // The edit list tells the player the exact start point of the sound.
            bx(m, b"edts", |m| {
                bx(m, b"elst", |m| {
                    u32b(m, 0);
                    u32b(m, if a.lead_ms > 0 { 2 } else { 1 });
                    if a.lead_ms > 0 {
                        u32b(m, a.lead_ms);
                        u32b(m, 0xffff_ffff); // empty edit: silence
                        u32b(m, 0x10000);
                    }
                    u32b(m, a_ms);
                    u32b(m, 0);
                    u32b(m, 0x10000);
                });
            });
            bx(m, b"mdia", |m| {
                mdhd_hdlr(m, A_RATE, a_samples, b"soun", a.name);
                bx(m, b"minf", |m| {
                    bx(m, b"smhd", |m| zeros(m, 8));
                    dinf(m);
                    bx(m, b"stbl", |m| {
                        bx(m, b"stsd", |m| {
                            u32b(m, 0);
                            u32b(m, 1);
                            mp4a(m, a.bitrate);
                        });
                        bx(m, b"stts", |m| {
                            u32b(m, 0);
                            u32b(m, 1);
                            u32b(m, a_count);
                            u32b(m, A_FRAME);
                        });
                        sample_tables(m, &chunks, i + 1, &mut a.frames.iter().map(|f| f.len() as u32), a_count, long);
                    });
                });
            });
        });
        }
    });
    m
}

/// All that is in the file before the data, and the length of the data.
pub fn header(v: &VideoInfo, frames: &[Frame], audio: &[AudioInfo]) -> (Vec<u8>, u64) {
    let data_len: u64 =
        frames.iter().map(|f| f.data.len() as u64).sum::<u64>() + audio.iter().flat_map(|a| &a.frames).map(|f| f.len() as u64).sum::<u64>();
    // From 4 GB on, the places in the file need 64 bits.
    let long = data_len > 0xf000_0000;
    let mut head = Vec::new();
    bx(&mut head, b"ftyp", |m| {
        m.extend_from_slice(b"isom");
        u32b(m, 0x200);
        m.extend_from_slice(b"isomiso2avc1mp41");
    });
    // The index size does not depend on the offsets. Build it one time to learn its size.
    let moov_len = build_moov(v, frames, audio, 0, long).len();
    let data_start = (head.len() + moov_len + if long { 16 } else { 8 }) as u64;
    head.extend_from_slice(&build_moov(v, frames, audio, data_start, long));
    u32b(&mut head, if long { 1 } else { data_len as u32 + 8 });
    head.extend_from_slice(b"mdat");
    if long {
        head.extend_from_slice(&(data_len + 16).to_be_bytes());
    }
    (head, data_len)
}

/// Write a clip. `frames` must start with a keyframe.
pub fn write(path: &Path, v: &VideoInfo, frames: &[Frame], audio: &[AudioInfo]) -> io::Result<(u64, std::path::PathBuf)> {
    if frames.is_empty() || v.sps.len() < 4 || v.pps.is_empty() {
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
    for c in layout(frames, audio, v.fps, head.len() as u64) {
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
    use std::os::windows::ffi::OsStrExt;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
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
