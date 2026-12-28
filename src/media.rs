//! Clips on the disk: list, thumbnails, playback and trim. All decoding is done by Windows.

use crate::app::wide;
use crate::cut::{Joint, Sound};
use crate::gfx::Img;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::SystemTime;
use windows::core::{implement, w, Error, Interface, Result, HRESULT, BSTR, PCWSTR, PROPVARIANT};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Ole::{DoDragDrop, IDropSource, IDropSource_Impl, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

#[derive(Clone)]
pub struct Clip {
    pub path: PathBuf,
    pub time: SystemTime,
    pub bytes: u64,
    /// Seconds. Known after the thumbnail was loaded.
    pub len: Option<f64>,
    /// The game it shows. `rescan` in `ui.rs` fills it in.
    pub game: Option<String>,
}

impl Clip {
    pub fn name(&self) -> String {
        self.path.file_stem().map_or(String::new(), |s| s.to_string_lossy().into_owned())
    }
}

/// All clips in the folder and its direct subfolders. The newest is first.
pub fn scan(folder: &Path) -> Vec<Clip> {
    fn add(dir: &Path, deep: bool, out: &mut Vec<Clip>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            let path = e.path();
            if m.is_dir() {
                if deep {
                    add(&path, false, out);
                }
                continue;
            }
            let ext = path.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
            if matches!(ext.as_str(), "mp4" | "mkv" | "mov") {
                out.push(Clip { path, time: m.modified().unwrap_or(SystemTime::UNIX_EPOCH), bytes: m.len(), len: None, game: None });
            }
        }
    }
    let mut v = vec![];
    // The Windows shell takes only `\\` in paths.
    let folder = &PathBuf::from(folder.display().to_string().replace('/', "\\"));
    add(folder, true, &mut v);
    v.sort_by(|a, b| b.time.cmp(&a.time));
    v
}

unsafe fn shell_item(path: &Path) -> Result<IShellItem2> {
    let t = wide(&path.display().to_string().replace('/', "\\"));
    SHCreateItemFromParsingName(PCWSTR(t.as_ptr()), None)
}

/// The thumbnail and the length of a clip, from the Windows thumbnail cache.
pub unsafe fn thumb(path: &Path, width: u32) -> (Option<Img>, Option<f64>) {
    let Ok(item) = shell_item(path) else { return (None, None) };
    // System.Media.Duration, in 100 ns
    let key = PROPERTYKEY { fmtid: windows::core::GUID::from_u128(0x64440490_4c8b_11d1_8b70_080036b11a03), pid: 3 };
    let len = item.GetUInt64(&key).ok().map(|t| t as f64 / 1e7);
    let img = (|| -> Result<Img> {
        let f: IShellItemImageFactory = item.cast()?;
        let hbm = f.GetImage(SIZE { cx: width as i32, cy: (width * 9 / 16) as i32 }, SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK)?;
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let r = wic.CreateBitmapFromHBITMAP(hbm, HPALETTE::default(), WICBitmapIgnoreAlpha).and_then(|b| {
            let (mut w, mut h) = (0, 0);
            b.GetSize(&mut w, &mut h)?;
            // Windows often gives a much larger picture. A small one needs less RAM and is faster to draw.
            let small = wic.CreateBitmapScaler()?;
            if w > width {
                let to = (width, (h * width / w).max(1));
                small.Initialize(&b, to.0, to.1, WICBitmapInterpolationModeFant)?;
                (w, h) = to;
            }
            let b: IWICBitmapSource = if (w, h) == (width, h) && small.GetSize(&mut 0, &mut 0).is_ok() { small.cast()? } else { b.cast()? };
            let mut px = vec![0u8; (w * h * 4) as usize];
            b.CopyPixels(std::ptr::null(), w * 4, &mut px)?;
            Ok(Img { w, h, px })
        });
        let _ = DeleteObject(hbm);
        r
    })();
    (img.ok().or_else(|| frames(path, 1, width).ok().and_then(|mut v| v.pop())), len)
}

pub unsafe fn frames(path: &Path, n: usize, width: u32) -> Result<Vec<Img>> {
    let mut v = vec![];
    each_frame(path, n, width, &mut |_, i| {
        v.push(i);
        true
    })?;
    Ok(v)
}

/// Decode `n` pictures at equal distances, `width` pixels wide. For the timeline.
/// `sink` gets each picture at once. When it returns false, the work stops.
pub unsafe fn each_frame(path: &Path, n: usize, width: u32, sink: &mut dyn FnMut(usize, Img) -> bool) -> Result<()> {
    let mut attr = None;
    MFCreateAttributes(&mut attr, 1)?;
    let attr = attr.unwrap();
    attr.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
    let t = wide(&path.display().to_string());
    let rd = MFCreateSourceReaderFromURL(PCWSTR(t.as_ptr()), &attr)?;
    let v = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    rd.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    rd.SetStreamSelection(v, true)?;
    let ty = MFCreateMediaType()?;
    ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    ty.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
    rd.SetCurrentMediaType(v, None, &ty)?;
    let size = rd.GetCurrentMediaType(v)?.GetUINT64(&MF_MT_FRAME_SIZE)?;
    let (w, h) = ((size >> 32) as u32, size as u32);
    let total = duration(&rd);
    // The mean below needs two points next to each other.
    if w < 2 || h < 2 {
        return Err(no_video());
    }
    let (ow, oh) = (width, (width * h / w).max(1));
    for i in 0..n {
        let at = (total as f64 * (i as f64 + 0.5) / n as f64) as i64;
        rd.SetCurrentPosition(&windows::core::GUID::zeroed(), &PROPVARIANT::from(at))?;
        let (mut flags, mut time, mut sample) = (0, 0, None);
        for _ in 0..8 {
            rd.ReadSample(v, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))?;
            if sample.is_some() || flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
        }
        let Some(s) = sample else { continue };
        let buf = s.ConvertToContiguousBuffer()?;
        let (mut p, mut len) = (std::ptr::null_mut(), 0);
        buf.Lock(&mut p, None, Some(&mut len))?;
        let src = std::slice::from_raw_parts(p, len as usize);
        let mut px = vec![255u8; (ow * oh * 4) as usize];
        if src.len() >= (w * h * 4) as usize {
            // Mean of 2x2 source points for each output point: good enough for small pictures.
            for y in 0..oh {
                for x in 0..ow {
                    let (sx, sy) = ((x * w / ow).min(w - 2), (y * h / oh).min(h - 2));
                    let (dx, dy) = ((w / ow / 2).clamp(1, w - 1 - sx), (h / oh / 2).clamp(1, h - 1 - sy));
                    for c in 0..3 {
                        let g = |xx: u32, yy: u32| src[((yy * w + xx) * 4 + c) as usize] as u32;
                        px[((y * ow + x) * 4 + c) as usize] = ((g(sx, sy) + g(sx + dx, sy) + g(sx, sy + dy) + g(sx + dx, sy + dy)) / 4) as u8;
                    }
                }
            }
        }
        let _ = buf.Unlock();
        if !sink(i, Img { w: ow, h: oh, px }) {
            break;
        }
    }
    Ok(())
}

/// The loudness in `n` equal parts, 0 to 1. Of several sound tracks, the loudest counts in each part.
pub unsafe fn levels(path: &Path, n: usize, go_on: &dyn Fn() -> bool) -> Result<Vec<f32>> {
    let t = wide(&path.display().to_string());
    let rd = MFCreateSourceReaderFromURL(PCWSTR(t.as_ptr()), None)?;
    let total = duration(&rd).max(1);
    rd.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    let (mut tracks, mut i) = (vec![], 0);
    while let Ok(ty) = rd.GetNativeMediaType(i, 0) {
        if ty.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Audio {
            let ty = MFCreateMediaType()?;
            ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            ty.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            ty.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            if rd.SetCurrentMediaType(i, None, &ty).is_ok() {
                rd.SetStreamSelection(i, true)?;
                tracks.push(i);
            }
        }
        i += 1;
    }
    let mut sum = vec![vec![(0f64, 0u32); n]; tracks.len()];
    let mut left = tracks.len();
    while left > 0 && go_on() {
        let (mut idx, mut flags, mut time, mut sample) = (0, 0, 0, None);
        rd.ReadSample(MF_SOURCE_READER_ANY_STREAM.0 as u32, 0, Some(&mut idx), Some(&mut flags), Some(&mut time), Some(&mut sample))?;
        left -= (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0) as usize;
        let (Some(s), Some(k)) = (sample, tracks.iter().position(|t| *t == idx)) else { continue };
        let buf = s.ConvertToContiguousBuffer()?;
        let (mut p, mut len) = (std::ptr::null_mut(), 0);
        buf.Lock(&mut p, None, Some(&mut len))?;
        let pcm = std::slice::from_raw_parts(p as *const i16, len as usize / 2);
        let cell = &mut sum[k][((time.max(0) as f64 / total as f64 * n as f64) as usize).min(n - 1)];
        // Each third value is enough for a line of some pixels.
        cell.0 += pcm.iter().step_by(3).map(|v| (*v as f64 / 32768.0).powi(2)).sum::<f64>();
        cell.1 += pcm.len().div_ceil(3) as u32;
        let _ = buf.Unlock();
    }
    // The root makes quiet parts visible, as the ear hears them.
    let level = |c: (f64, u32)| if c.1 == 0 { 0.0 } else { ((c.0 / c.1 as f64).sqrt() as f32).sqrt() };
    let mut v: Vec<f32> = (0..n).map(|i| sum.iter().map(|t| level(t[i])).fold(0.0, f32::max)).collect();
    let top = v.iter().fold(0f32, |a, b| a.max(*b));
    if top > 0.05 {
        v.iter_mut().for_each(|x| *x /= top);
    }
    Ok(v)
}

unsafe fn duration(rd: &IMFSourceReader) -> i64 {
    rd.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
        .ok()
        .and_then(|v| u64::try_from(&v).ok())
        .unwrap_or(0) as i64
}

/// The exact picture at `t`. 64 pixels wide, only how bright it is.
unsafe fn exact(path: &Path, t: f64) -> Result<Vec<u8>> {
    let mut last = None;
    pictures(path, t, t + 0.001, &mut |_, p| last = Some(p))?;
    last.ok_or(no_video())
}

/// Decode from the keyframe before `t`. `f` gets the last picture before `t`, and all until `end`.
unsafe fn pictures(path: &Path, t: f64, end: f64, f: &mut dyn FnMut(f64, Vec<u8>)) -> Result<()> {
    let mut attr = None;
    MFCreateAttributes(&mut attr, 1)?;
    let attr = attr.unwrap();
    attr.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
    let name = wide(&path.display().to_string());
    let rd = MFCreateSourceReaderFromURL(PCWSTR(name.as_ptr()), &attr)?;
    let v = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    rd.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    rd.SetStreamSelection(v, true)?;
    let size = rd.GetNativeMediaType(v, 0)?.GetUINT64(&MF_MT_FRAME_SIZE)?;
    // The decoder gives NV12 at once. Most of the time would go into the change to colours.
    let mut plain = false;
    for sub in [&MFVideoFormat_NV12, &MFVideoFormat_RGB32] {
        let ty = MFCreateMediaType()?;
        ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        ty.SetGUID(&MF_MT_SUBTYPE, sub)?;
        let r = rd.SetCurrentMediaType(v, None, &ty);
        plain = *sub == MFVideoFormat_NV12;
        if r.is_ok() || !plain {
            r?;
            break;
        }
    }
    rd.SetCurrentPosition(&windows::core::GUID::zeroed(), &PROPVARIANT::from((t * 1e7) as i64))?;
    let row = std::cell::Cell::new((rd.GetCurrentMediaType(v)?.GetUINT64(&MF_MT_FRAME_SIZE)? >> 32) as usize);
    let mut give = |time: f64, s: &IMFSample| -> Result<()> {
        let buf = s.ConvertToContiguousBuffer()?;
        let (mut p, mut len) = (std::ptr::null_mut(), 0);
        buf.Lock(&mut p, None, Some(&mut len))?;
        let (px, w, h) = (std::slice::from_raw_parts(p, len as usize), (size >> 32) as usize, size as u32 as usize);
        f(time, if plain { bright(px, w, h, row.get()) } else { small(px, w, h) });
        buf.Unlock()
    };
    let mut before: Option<(f64, IMFSample)> = None;
    let mut any = false;
    loop {
        let (mut flags, mut time, mut sample) = (0, 0, None);
        rd.ReadSample(v, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))?;
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            // Now the decoder knows how long its rows are.
            row.set((rd.GetCurrentMediaType(v)?.GetUINT64(&MF_MT_FRAME_SIZE)? >> 32) as usize);
        }
        let time = time as f64 / 1e7;
        let over = flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0;
        if over || (sample.is_some() && time > t) {
            if let Some((time, s)) = before.take() {
                give(time, &s)?;
                any = true;
            }
        }
        let Some(s) = sample else {
            if over {
                return Ok(());
            }
            continue;
        };
        if time <= t {
            before = Some((time, s));
        } else if time <= end || !any {
            give(time, &s)?;
            any = true;
        } else {
            return Ok(());
        }
    }
}

/// The same as `small` for an NV12 picture with rows of `row` bytes.
fn bright(px: &[u8], w: usize, h: usize, row: usize) -> Vec<u8> {
    let at = |i: usize| px.get((i / 64 * h / 36) * row + i % 64 * w / 64).copied().unwrap_or(16);
    (0..36 * 64).map(|i| ((at(i) as i32 - 16) * 255 / 219).clamp(0, 255) as u8).collect()
}

fn small(px: &[u8], w: usize, h: usize) -> Vec<u8> {
    (0..36 * 64).map(|i| px.get(((i / 64 * h / 36) * w + i % 64 * w / 64) * 4 + 1).copied().unwrap_or(0)).collect()
}

fn differ(a: &[u8], b: &[u8]) -> f64 {
    a.iter().zip(b).map(|(x, y)| (*x as f64 - *y as f64).abs()).sum::<f64>() / a.len() as f64
}

/// Write these parts of the clip one after the other, without a new encode of the picture: no quality loss.
/// Each part is from and to, in seconds.
/// `how` changes the sound. With `over` the new file takes the place of the old one,
/// and the old one goes to the recycle bin.
pub unsafe fn trim(path: &Path, parts: &[(f64, f64)], how: &Sound, over: bool) -> Result<PathBuf> {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    // A cut of "x cut 2" is "x cut 3".
    let base = stem.rfind(" cut").filter(|i| stem[i + 4..].trim().bytes().all(|b| b.is_ascii_digit())).map_or(&stem[..], |i| &stem[..i]);
    let label = crate::games::label(path);
    // An mkv file becomes an mp4 file.
    let mut out = path.with_extension("mp4");
    let mut i = 1;
    while out.exists() && !(over && out == path) {
        out = path.with_file_name(format!("{base} cut{}.mp4", if i > 1 { format!(" {i}") } else { String::new() }));
        i += 1;
    }
    // Not a clip name: the library does not show it.
    let tmp = path.with_file_name(own_name("openclip-part"));
    let r = make_cut(path, &tmp, parts, how).and_then(|joints| {
        // Never give the user a clip without a picture, and never replace a good clip by it.
        if !same_pictures(path, &tmp, &joints) {
            return Err(no_video());
        }
        let time = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        // The old clip gets another name first. Only when the new one is in its place, the old one goes away.
        let mut old = path.with_file_name(format!("{stem} old"));
        if over {
            let ext = path.extension().unwrap_or_default().to_string_lossy();
            old = (1..).map(|i| path.with_file_name(format!("{stem} old{}.{ext}", if i > 1 { format!(" {i}") } else { String::new() }))).find(|p| !p.exists()).unwrap();
            std::fs::rename(path, &old)?;
        }
        // Another program can take the name while the cut runs. Then this one gets a number.
        match crate::mp4::settle(&tmp, &out) {
            Ok(p) => out = p,
            Err(e) => {
                if over {
                    std::fs::rename(&old, path)?;
                }
                return Err(e.into());
            }
        }
        if over {
            // The user said that this one goes away, so it needs no question.
            recycle(&[old], false);
        }
        if let Some(g) = label {
            let _ = crate::games::set(&out, &g);
        }
        // The place in the library stays. One second more, so Windows makes a new thumbnail.
        if let (true, Some(t), Ok(f)) = (over, time, std::fs::File::options().write(true).open(&out)) {
            let _ = f.set_modified(t + std::time::Duration::from_secs(1));
        }
        Ok(())
    });
    let _ = std::fs::remove_file(&tmp);
    r.map(|_| out)
}

/// A name for a file that is only there for a moment. Two processes can work in the same folder.
pub fn own_name(ext: &str) -> String {
    static NR: AtomicU32 = AtomicU32::new(0);
    format!("openclip-{}-{}.{ext}", std::process::id(), NR.fetch_add(1, Ordering::Relaxed))
}

/// Returns where each part is in the new file.
pub unsafe fn make_cut(path: &Path, out: &Path, parts: &[(f64, f64)], how: &Sound) -> Result<Vec<Joint>> {
    let own = |p: &Path, parts: &[(f64, f64)]| {
        let list = std::cell::OnceCell::new();
        let sound = |q: &Path, x: f64, y: f64| {
            let list: &[u32] = if q == p { list.get_or_init(|| tracks_to_play(p, &|| true).unwrap_or_default()) } else { &[] };
            complete(q, list, x, y).map_err(|e| std::io::Error::other(e.message()))
        };
        let run = |encode: crate::cut::Encode| crate::cut::cut(p, out, parts, how, &|t| first_picture(p).map_or(0.0, |w| w - t), &sound, encode);
        // The places where new and old pictures meet. They must show the same as the old clip.
        let seams = std::cell::RefCell::new(vec![]);
        let t = run(&|x, y, to| {
            seams.borrow_mut().push((x, y));
            crate::share::again(p, to, x, y).map_err(|e| std::io::Error::other(e.message()))
        })?;
        let end = seconds(p).unwrap_or(f64::MAX);
        let good = seams.borrow().iter().all(|(x, y)| {
            // The part that these pictures belong to.
            let Some((j, (_, b))) = t.iter().zip(parts).rev().find(|(_, p)| p.0 < x + 0.05) else { return true };
            let good = |x: f64| same_picture(p, out, j.old, j.new, (x - j.old).max(0.0));
            good(*x) && (*y > b.min(end) - 0.1 || good(*y))
        });
        if good {
            return Ok(t);
        }
        crate::log::note("The new pictures at the start of a cut are not right, so the old ones stay in the file");
        run(&|_, _, _| Err(no_video().into()))
    };
    if let Ok(t) = own(path, parts) {
        return Ok(t);
    }
    // Not a normal mp4 or mkv file: Windows writes the mp4 file. It starts at the keyframe before `a`.
    let step = out.with_file_name(own_name("mp4"));
    let (Some(first), Some(last)) = (parts.first(), parts.last()) else { return Err(no_video()) };
    let r = trim_to(path, &step, first.0, last.1).and_then(|key| {
        let mut parts: Vec<(f64, f64)> = parts.iter().map(|p| ((p.0 - key).max(0.0), p.1 - key)).collect();
        parts.last_mut().unwrap().1 = 1e9;
        let mut t = own(&step, &parts)?;
        t.iter_mut().for_each(|j| j.old += key);
        Ok(t)
    });
    let _ = std::fs::remove_file(&step);
    r
}

/// The sound from `a` to `b` seconds, as 48 kHz stereo.
pub unsafe fn pcm(path: &Path, a: f64, b: f64) -> Result<Vec<f32>> {
    pcm_of(path, MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, a, b)
}

/// The same for stream `i` of the file, in the order of Windows.
unsafe fn pcm_of(path: &Path, i: u32, a: f64, b: f64) -> Result<Vec<f32>> {
    let t = wide(&path.display().to_string());
    let rd = MFCreateSourceReaderFromURL(PCWSTR(t.as_ptr()), None)?;
    rd.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    rd.SetStreamSelection(i, true)?;
    let ty = MFCreateMediaType()?;
    ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    ty.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
    rd.SetCurrentMediaType(i, None, &ty)?;
    let ty = rd.GetCurrentMediaType(i)?;
    let (rate, ch) = (ty.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)? as f64, ty.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?.max(1) as usize);
    rd.SetCurrentPosition(&windows::core::GUID::zeroed(), &PROPVARIANT::from(((a - 0.2).max(0.0) * 1e7) as i64))?;
    // First in the rate of the file. Blocks without a gap stay together, at the mean of their times:
    // an mkv file has times in whole ms, and blocks exactly at these times would click.
    let mut v = vec![[0f32; 2]; ((b - a).max(0.0).min(36000.0) * rate) as usize + 1];
    let mut put = |run: &mut Vec<[f32; 2]>, off: &mut (f64, u32)| {
        let at = (off.0 / off.1.max(1) as f64).round() as i64;
        for (k, x) in run.drain(..).enumerate() {
            if let Some(o) = usize::try_from(at + k as i64).ok().and_then(|k| v.get_mut(k)) {
                *o = x;
            }
        }
        *off = (0.0, 0);
    };
    // The blocks that are together, and the sum of the places where their first sample should be.
    let (mut run, mut off) = (vec![], (0f64, 0u32));
    loop {
        let (mut flags, mut time, mut sample) = (0, 0, None);
        rd.ReadSample(i, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 || time as f64 / 1e7 > b {
            break;
        }
        let Some(s) = sample else { continue };
        let buf = s.ConvertToContiguousBuffer()?;
        let (mut p, mut len) = (std::ptr::null_mut(), 0);
        buf.Lock(&mut p, None, Some(&mut len))?;
        let at = (time as f64 / 1e7 - a) * rate - run.len() as f64;
        if off.1 > 0 && (at - off.0 / off.1 as f64).abs() > rate / 50.0 {
            let n = run.len() as f64;
            put(&mut run, &mut off);
            off = (at + n, 1);
        } else {
            off = (off.0 + at, off.1 + 1);
        }
        run.extend(std::slice::from_raw_parts(p as *const f32, len as usize / 4).chunks_exact(ch).map(|f| [f[0], f[1.min(ch - 1)]]));
        let _ = buf.Unlock();
    }
    put(&mut run, &mut off);
    let step = rate / crate::audio::RATE as f64;
    let n = (v.len() as f64 / step) as usize;
    let mut out = Vec::with_capacity(n * 2);
    for k in 0..n {
        let x = k as f64 * step;
        let (i, part) = (x as usize, x.fract() as f32);
        let (p, q) = (v[i], v[(i + 1).min(v.len() - 1)]);
        out.extend([p[0] + (q[0] - p[0]) * part, p[1] + (q[1] - p[1]) * part]);
    }
    Ok(out)
}

/// The sum of the streams in `list`. Empty: the first sound of the file.
unsafe fn complete(path: &Path, list: &[u32], a: f64, b: f64) -> Result<Vec<f32>> {
    let Some((first, more)) = list.split_first() else { return pcm(path, a, b) };
    let mut sum = pcm_of(path, *first, a, b)?;
    for i in more {
        sum.iter_mut().zip(pcm_of(path, *i, a, b)?).for_each(|(o, x)| *o += x);
    }
    Ok(sum)
}

/// The time at which Windows shows the first picture. For files with an edit list this is not the time in the file.
unsafe fn first_picture(path: &Path) -> Result<f64> {
    let name = wide(&path.display().to_string());
    let rd = MFCreateSourceReaderFromURL(PCWSTR(name.as_ptr()), None)?;
    let v = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    rd.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    rd.SetStreamSelection(v, true)?;
    // The data as it is in the file: nothing is decoded.
    let (mut flags, mut time, mut sample) = (0, 0, None);
    while sample.is_none() && flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 == 0 {
        rd.ReadSample(v, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))?;
    }
    sample.map(|_| time as f64 / 1e7).ok_or(no_video())
}

/// Is there the right picture in each part of the new clip?
pub unsafe fn same_pictures(old: &Path, new: &Path, joints: &[Joint]) -> bool {
    joints.iter().all(|j| same_picture(old, new, j.old, j.new, j.test))
}

/// A part starts at `a` in the old clip and at `o` in the new one. Do both show the same picture `t` seconds later?
pub unsafe fn same_picture(old: &Path, new: &Path, a: f64, o: f64, t: f64) -> bool {
    // Before its first picture the old clip shows nothing. The new one starts with that picture.
    let a = a.max(first_picture(old).unwrap_or(0.0));
    let Ok(want) = exact(old, a + t + 0.004) else { return exact(new, o + t).is_ok() };
    let t = o + t;
    // The times can differ by a part of a frame. So look at all pictures near that time.
    let mut best = f64::MAX;
    let _ = pictures(new, t, t + 0.06, &mut |time, p| if time > t - 0.05 { best = best.min(differ(&want, &p)) });
    best < 6.0
}

/// The length of a clip.
pub unsafe fn seconds(path: &Path) -> Result<f64> {
    let t = wide(&path.display().to_string());
    Ok(duration(&MFCreateSourceReaderFromURL(PCWSTR(t.as_ptr()), None)?) as f64 / 1e7)
}

/// Returns the time of the keyframe at which the new file starts.
unsafe fn trim_to(path: &Path, out: &Path, a: f64, b: f64) -> Result<f64> {
    let (src, dst) = (wide(&path.display().to_string()), wide(&out.display().to_string()));
    let rd = MFCreateSourceReaderFromURL(PCWSTR(src.as_ptr()), None)?;
    let wr = MFCreateSinkWriterFromURL(PCWSTR(dst.as_ptr()), None, None)?;
    let mut map = vec![];
    let mut video = None;
    let mut i = 0;
    while let Ok(ty) = rd.GetNativeMediaType(i, 0) {
        rd.SetStreamSelection(i, true)?;
        let o = wr.AddStream(&ty)?;
        wr.SetInputMediaType(o, &ty, None)?;
        if ty.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Video {
            video = Some(i);
        }
        map.push(o);
        i += 1;
    }
    let video = video.ok_or(no_video())?;
    wr.BeginWriting()?;
    rd.SetCurrentPosition(&windows::core::GUID::zeroed(), &PROPVARIANT::from((a * 1e7) as i64))?;
    // The picture starts at the keyframe before `a`, but the sound starts at `a`.
    // Find the keyframe and go there again, so both start at the same moment.
    loop {
        let (mut flags, mut time, mut sample) = (0, 0, None);
        rd.ReadSample(video, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))?;
        if sample.is_some() {
            rd.SetCurrentPosition(&windows::core::GUID::zeroed(), &PROPVARIANT::from(time))?;
            break;
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            return Err(no_video());
        }
    }
    let end = (b * 1e7) as i64;
    // The first video frame after the seek is a keyframe. It is the zero point of the new file.
    let mut zero = None;
    let mut early: Vec<(u32, i64, IMFSample)> = vec![];
    let mut done = vec![false; map.len()];
    while done.iter().any(|d| !d) {
        let (mut idx, mut flags, mut time, mut sample) = (0, 0, 0, None);
        rd.ReadSample(MF_SOURCE_READER_ANY_STREAM.0 as u32, 0, Some(&mut idx), Some(&mut flags), Some(&mut time), Some(&mut sample))?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            done[idx as usize] = true;
        }
        let Some(s) = sample else { continue };
        if time >= end {
            done[idx as usize] = true;
            rd.SetStreamSelection(idx, false)?;
            continue;
        }
        if zero.is_none() {
            if idx != video {
                early.push((idx, time, s));
                continue;
            }
            zero = Some(time);
            for (idx, time2, s) in early.drain(..) {
                if time2 >= time {
                    s.SetSampleTime(time2 - time)?;
                    wr.WriteSample(map[idx as usize], &s)?;
                }
            }
        }
        let t = time - zero.unwrap();
        if t >= 0 {
            s.SetSampleTime(t)?;
            wr.WriteSample(map[idx as usize], &s)?;
        }
    }
    wr.Finalize()?;
    zero.map(|t| t as f64 / 1e7).ok_or(no_video())
}

pub fn no_video() -> windows::core::Error {
    windows::core::Error::from(E_FAIL)
}

/// The separate sounds of a clip for the player.
#[derive(Default)]
struct Parts {
    sound: Arc<Tracks>,
    /// 1000 = no change.
    level: [AtomicU32; 3],
}

impl Parts {
    /// Make the sound of the player from the parts. `time` is the place in the clip in seconds.
    fn mix(&self, out: &mut [f32], channels: usize, rate: f64, time: f64) {
        // Until the first piece is there, the sound of the file plays on.
        if !self.sound.on() {
            return;
        }
        let level = [0, 1, 2].map(|i| self.level[i].load(Ordering::Relaxed) as f32 / 1000.0);
        if level == [1.0; 3] {
            // The user can change a level at any moment.
            return self.sound.go(time);
        }
        self.sound.play(out, channels, rate, time, &level);
    }
}

/// All sound streams of the file, and its length in seconds.
unsafe fn sounds(path: &Path) -> Result<(Vec<u32>, f64)> {
    let t = wide(&path.display().to_string());
    let rd = MFCreateSourceReaderFromURL(PCWSTR(t.as_ptr()), None)?;
    let (mut list, mut i) = (vec![], 0);
    loop {
        match rd.GetNativeMediaType(i, 0) {
            Ok(ty) if ty.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Audio => list.push(i),
            Ok(_) => {}
            // Only this one is the end of the list.
            Err(e) if e.code() == MF_E_INVALIDSTREAMNUMBER => break,
            Err(e) => return Err(e),
        }
        i += 1;
    }
    Ok((list, duration(&rd) as f64 / 1e7))
}

/// Is there something to hear from `a` to `b` seconds, in any track? An error: Windows cannot decode a track.
pub unsafe fn loud(path: &Path, a: f64, b: f64) -> Result<bool> {
    let mut bad = None;
    for i in sounds(path)?.0 {
        let mut at = a;
        while at < b {
            match pcm_of(path, i, at, (at + 30.0).min(b)) {
                Ok(v) if v.iter().any(|x| x.abs() > 1e-4) => return Ok(true),
                Ok(_) => at += 30.0,
                Err(e) => {
                    bad = Some(e);
                    break;
                }
            }
        }
    }
    bad.map_or(Ok(false), Err)
}

/// The streams that together are the complete sound. Empty: there are fewer than two, or the clip is from OpenClip.
/// Windows plays only the last track. In clips of other programs that can be the microphone alone.
unsafe fn tracks_to_play(path: &Path, go_on: &dyn Fn() -> bool) -> Result<Vec<u32>> {
    if crate::cut::parts(path).0.contains(&true) {
        return Ok(vec![]);
    }
    let (list, len) = sounds(path)?;
    if list.len() < 2 {
        return Ok(vec![]);
    }
    // A short clip completely. Of a long one ten pieces are enough.
    let mut same = crate::cut::Overlap::new(list.len());
    // Most clips are clear after the first 3 s, so the player does not have to wait.
    let (mut at, mut size) = (0.0, 3.0);
    while at < len && go_on() && !same.sure() {
        // A track that Windows cannot decode counts as silent.
        let v: Vec<Vec<f32>> = list.iter().map(|i| pcm_of(path, *i, at, (at + size).min(len)).unwrap_or_default()).collect();
        same.add(&v);
        at += if at == 0.0 { size } else { (len / 10.0).max(size) };
        size = 10.0;
    }
    Ok(same.needed().into_iter().map(|k| list[k]).collect())
}

/// Sound that takes the place of the one that Windows plays: the complete sound of a clip that has several tracks,
/// or its separate sounds. A thread decodes the piece that plays and the next one,
/// so a long clip needs no more RAM than a short one.
#[derive(Default)]
struct Tracks {
    now: Mutex<Pieces>,
    news: Condvar,
}

#[derive(Default)]
struct Pieces {
    /// Does the player need this sound? None: not known yet.
    on: Option<bool>,
    want: usize,
    /// The place after the last block that was played, in samples.
    next: f64,
    /// Number of the piece and its sounds, 48 kHz stereo.
    got: Vec<(usize, Vec<Vec<i16>>)>,
    quit: bool,
}

impl Tracks {
    /// Samples in one piece: 10 s.
    const PIECE: usize = crate::audio::RATE as usize * 10;
    /// The longest time that the player waits for a piece. It has more sound than this ready.
    const WAIT: std::time::Duration = std::time::Duration::from_millis(500);

    fn start(self: &Arc<Self>, path: &Path) {
        let (me, path) = (self.clone(), path.to_path_buf());
        std::thread::spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let list = tracks_to_play(&path, &|| !me.now.lock().unwrap().quit).unwrap_or_default();
            me.now.lock().unwrap().on = Some(!list.is_empty());
            me.news.notify_all();
            if !list.is_empty() {
                me.serve(&|from| {
                    let mut sum = vec![0f32; Self::PIECE * 2];
                    for i in &list {
                        let v = pcm_of(&path, *i, from, from + 10.0).unwrap_or_default();
                        sum.iter_mut().zip(v).for_each(|(o, x)| *o += x);
                    }
                    vec![Self::short(&sum)]
                });
            }
            CoUninitialize();
        });
    }

    /// The same for the separate sounds: game, voice and microphone.
    fn start_parts(self: &Arc<Self>, path: &Path) {
        let (me, path) = (self.clone(), path.to_path_buf());
        std::thread::spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            me.serve(&|from| {
                let one = |i| {
                    let step = std::env::temp_dir().join(own_name("part"));
                    let v = crate::cut::take_part(&path, &step, i, from, from + 10.0).ok().and_then(|at| pcm(&step, at, at + 10.0).ok());
                    let _ = std::fs::remove_file(&step);
                    // A clip does not need to have all three.
                    Self::short(&v.unwrap_or_default())
                };
                (0..3).map(one).collect()
            });
            CoUninitialize();
        });
    }

    fn short(v: &[f32]) -> Vec<i16> {
        v.iter().map(|x| (x * 32767.0) as i16).collect()
    }

    /// Get the pieces ready until the player is gone. `load` gives the sounds of 10 s from a second.
    fn serve(&self, load: &dyn Fn(f64) -> Vec<Vec<i16>>) {
        loop {
            let missing = |p: &Pieces| (p.want..p.want + 2).find(|n| !p.got.iter().any(|g| g.0 == *n));
            let mut p = self.news.wait_while(self.now.lock().unwrap(), |p| !p.quit && missing(p).is_none()).unwrap();
            if p.quit {
                break;
            }
            let n = missing(&p).unwrap();
            let want = p.want;
            p.got.retain(|g| g.0 == want || g.0 == want + 1);
            drop(p);
            let v = load((n * 10) as f64);
            let mut p = self.now.lock().unwrap();
            p.got.push((n, v));
            p.on = Some(true);
            drop(p);
            self.news.notify_all();
        }
    }

    /// The first piece is there.
    fn on(&self) -> bool {
        self.now.lock().unwrap().on == Some(true)
    }

    /// The player goes to this second.
    fn go(&self, time: f64) {
        let want = (time.max(0.0) / 10.0) as usize;
        if std::mem::replace(&mut self.now.lock().unwrap().want, want) != want {
            self.news.notify_all();
        }
    }

    /// Put the sum of the sounds, each with its level, in place of the track that Windows plays. False: that track is right.
    fn play(&self, out: &mut [f32], channels: usize, rate: f64, time: f64, level: &[f32]) -> bool {
        let p = self.now.lock().unwrap();
        let mut p = self.news.wait_timeout_while(p, Self::WAIT, |p| !p.quit && p.on.is_none()).unwrap().0;
        if p.on != Some(true) || p.quit {
            return false;
        }
        let step = crate::audio::RATE as f64 / rate;
        let mut first = time.max(0.0) * crate::audio::RATE as f64;
        // The times of an mkv file are in whole ms. Small differences are not a jump, and following them would click.
        if (first - p.next).abs() < crate::audio::RATE as f64 / 50.0 {
            first = p.next;
        }
        p.next = first + (out.len() / channels) as f64 * step;
        let first = first.round() as usize;
        let want = first / Self::PIECE;
        if p.want != want {
            p.want = want;
            self.news.notify_all();
        }
        let p = self.news.wait_timeout_while(p, Self::WAIT, |p| !p.quit && !p.got.iter().any(|g| g.0 == want)).unwrap().0;
        for (k, o) in out.chunks_exact_mut(channels).enumerate() {
            let at = first + (k as f64 * step).round() as usize;
            let piece = p.got.iter().find(|g| g.0 == at / Self::PIECE);
            for (c, o) in o.iter_mut().enumerate() {
                let i = at % Self::PIECE * 2 + c;
                *o = piece.filter(|_| c < 2).map_or(0.0, |g| g.1.iter().zip(level).map(|(v, l)| v.get(i).map_or(0.0, |x| *x as f32 * l / 32768.0)).sum());
            }
        }
        true
    }

    fn quit(&self) {
        self.now.lock().unwrap().quit = true;
        self.news.notify_all();
    }
}

/// Makes the sound of the player louder than 100 %. The player itself can only make it quieter.
/// `gain` is 1000 for no change, and can change while the clip plays.
#[implement(IMFTransform)]
struct Louder {
    gain: Arc<AtomicU32>,
    parts: Arc<Parts>,
    tracks: Arc<Tracks>,
    ty: RefCell<Option<IMFMediaType>>,
    held: RefCell<Option<IMFSample>>,
}

const NOT_USED: HRESULT = E_NOTIMPL;

#[allow(non_snake_case)]
impl IMFTransform_Impl for Louder_Impl {
    fn GetStreamLimits(&self, a: *mut u32, b: *mut u32, c: *mut u32, d: *mut u32) -> Result<()> {
        unsafe { (*a, *b, *c, *d) = (1, 1, 1, 1) };
        Ok(())
    }
    fn GetStreamCount(&self, a: *mut u32, b: *mut u32) -> Result<()> {
        unsafe { (*a, *b) = (1, 1) };
        Ok(())
    }
    fn GetStreamIDs(&self, _: u32, _: *mut u32, _: u32, _: *mut u32) -> Result<()> {
        Err(NOT_USED.into())
    }
    fn GetInputStreamInfo(&self, _: u32, i: *mut MFT_INPUT_STREAM_INFO) -> Result<()> {
        unsafe { *i = MFT_INPUT_STREAM_INFO { dwFlags: MFT_INPUT_STREAM_PROCESSES_IN_PLACE.0 as u32, ..Default::default() } };
        Ok(())
    }
    fn GetOutputStreamInfo(&self, _: u32) -> Result<MFT_OUTPUT_STREAM_INFO> {
        // The sound changes in the block that came in. The same block goes out.
        Ok(MFT_OUTPUT_STREAM_INFO { dwFlags: MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32, ..Default::default() })
    }
    fn GetAttributes(&self) -> Result<IMFAttributes> {
        Err(NOT_USED.into())
    }
    fn GetInputStreamAttributes(&self, _: u32) -> Result<IMFAttributes> {
        Err(NOT_USED.into())
    }
    fn GetOutputStreamAttributes(&self, _: u32) -> Result<IMFAttributes> {
        Err(NOT_USED.into())
    }
    fn DeleteInputStream(&self, _: u32) -> Result<()> {
        Err(NOT_USED.into())
    }
    fn AddInputStreams(&self, _: u32, _: *const u32) -> Result<()> {
        Err(NOT_USED.into())
    }
    fn GetInputAvailableType(&self, _: u32, n: u32) -> Result<IMFMediaType> {
        if n > 0 {
            return Err(MF_E_NO_MORE_TYPES.into());
        }
        if let Some(t) = &*self.ty.borrow() {
            return Ok(t.clone());
        }
        unsafe {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
            Ok(t)
        }
    }
    fn GetOutputAvailableType(&self, _: u32, n: u32) -> Result<IMFMediaType> {
        if self.ty.borrow().is_none() {
            return Err(MF_E_TRANSFORM_TYPE_NOT_SET.into());
        }
        self.GetInputAvailableType(0, n)
    }
    fn SetInputType(&self, _: u32, t: Option<&IMFMediaType>, flags: u32) -> Result<()> {
        if let Some(t) = t {
            if unsafe { t.GetGUID(&MF_MT_SUBTYPE)? } != MFAudioFormat_Float {
                return Err(MF_E_INVALIDMEDIATYPE.into());
            }
        }
        if flags & MFT_SET_TYPE_TEST_ONLY.0 as u32 == 0 {
            *self.ty.borrow_mut() = t.cloned();
        }
        Ok(())
    }
    fn SetOutputType(&self, a: u32, t: Option<&IMFMediaType>, flags: u32) -> Result<()> {
        if t.is_none() {
            return Ok(());
        }
        self.SetInputType(a, t, flags)
    }
    fn GetInputCurrentType(&self, _: u32) -> Result<IMFMediaType> {
        self.ty.borrow().clone().ok_or(MF_E_TRANSFORM_TYPE_NOT_SET.into())
    }
    fn GetOutputCurrentType(&self, _: u32) -> Result<IMFMediaType> {
        self.GetInputCurrentType(0)
    }
    fn GetInputStatus(&self, _: u32) -> Result<u32> {
        Ok(if self.held.borrow().is_none() { MFT_INPUT_STATUS_ACCEPT_DATA.0 as u32 } else { 0 })
    }
    fn GetOutputStatus(&self) -> Result<u32> {
        Ok(if self.held.borrow().is_some() { MFT_OUTPUT_STATUS_SAMPLE_READY.0 as u32 } else { 0 })
    }
    fn SetOutputBounds(&self, _: i64, _: i64) -> Result<()> {
        Err(NOT_USED.into())
    }
    fn ProcessEvent(&self, _: u32, _: Option<&IMFMediaEvent>) -> Result<()> {
        Err(NOT_USED.into())
    }
    fn ProcessMessage(&self, m: MFT_MESSAGE_TYPE, _: usize) -> Result<()> {
        if m == MFT_MESSAGE_COMMAND_FLUSH {
            *self.held.borrow_mut() = None;
        }
        Ok(())
    }
    fn ProcessInput(&self, _: u32, s: Option<&IMFSample>, _: u32) -> Result<()> {
        if self.held.borrow().is_some() {
            return Err(MF_E_NOTACCEPTING.into());
        }
        let s = s.ok_or(Error::from(E_POINTER))?;
        let g = self.gain.load(Ordering::Relaxed) as f32 / 1000.0;
        unsafe {
            let b = s.ConvertToContiguousBuffer()?;
            let (mut p, mut len) = (std::ptr::null_mut(), 0);
            b.Lock(&mut p, None, Some(&mut len))?;
            let all = std::slice::from_raw_parts_mut(p as *mut f32, len as usize / 4);
            if let Some(t) = &*self.ty.borrow() {
                let (rate, ch) = (t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(48000), t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(2));
                #[cfg(test)]
                let before = all.to_vec();
                let (ch, rate, time) = (ch.max(1) as usize, rate as f64, s.GetSampleTime().unwrap_or(0) as f64 / 1e7);
                if !self.tracks.play(all, ch, rate, time, &[1.0]) {
                    self.parts.mix(all, ch, rate, time);
                }
                #[cfg(test)]
                tests::HEARD.lock().unwrap().push((s.GetSampleTime().unwrap_or(0) as f64 / 1e7, before, all.to_vec()));
            }
            if g != 1.0 {
                for x in all.iter_mut() {
                    *x = crate::cut::louder(*x, g);
                }
            }
            b.Unlock()?;
        }
        #[cfg(test)]
        tests::LOUD.fetch_add(1, Ordering::Relaxed);
        *self.held.borrow_mut() = Some(s.clone());
        Ok(())
    }
    fn ProcessOutput(&self, _: u32, n: u32, out: *mut MFT_OUTPUT_DATA_BUFFER, status: *mut u32) -> Result<()> {
        let s = self.held.borrow_mut().take().ok_or(Error::from(MF_E_TRANSFORM_NEED_MORE_INPUT))?;
        if n == 0 || out.is_null() {
            return Err(E_INVALIDARG.into());
        }
        unsafe {
            let o = &mut *out;
            o.pSample = std::mem::ManuallyDrop::new(Some(s));
            o.dwStatus = 0;
            if !status.is_null() {
                *status = 0;
            }
        }
        Ok(())
    }
}

#[implement(IMFMediaEngineNotify)]
struct Notify {
    hwnd: isize,
    msg: u32,
}

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _: usize, _: u32) -> Result<()> {
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(HWND(self.hwnd as *mut _), self.msg, WPARAM(event as usize), LPARAM(0));
            }
        }
        Ok(())
    }
}

/// The player of Windows. It works from each thread.
struct Engine {
    e: IMFMediaEngine,
    wic: IWICImagingFactory,
}

unsafe impl Send for Engine {}
unsafe impl Sync for Engine {}

type Bitmap = Option<(IWICBitmap, u32, u32)>;

impl Engine {
    unsafe fn new(path: &Path, hwnd: isize, msg: u32, fx: Louder) -> Result<Engine> {
        let f: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
        let mut attr = None;
        MFCreateAttributes(&mut attr, 2)?;
        let attr = attr.unwrap();
        let n: IMFMediaEngineNotify = Notify { hwnd, msg }.into();
        attr.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &n)?;
        attr.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
        let e = f.CreateInstance(0, &attr)?;
        let me = Engine { e, wic: CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
        // Tests make no sound.
        me.e.SetMuted(cfg!(test))?;
        let fx: IMFTransform = fx.into();
        // Without this effect the clip still plays, only not louder than 100 %.
        let _ = me.e.cast::<IMFMediaEngineEx>().and_then(|x| x.InsertAudioEffect(&fx, true));
        me.e.SetSource(&BSTR::from(path.display().to_string()))?;
        Ok(me)
    }
    unsafe fn ready(&self) -> bool {
        self.e.GetReadyState() >= 2
    }
    unsafe fn broken(&self) -> bool {
        self.e.GetError().is_ok()
    }
    /// Without this call the player stands still. True: there is a new picture.
    unsafe fn tick(&self) -> bool {
        let mut time = 0i64;
        // S_OK = there is a new picture, S_FALSE = there is none.
        (Interface::vtable(&self.e).OnVideoStreamTick)(self.e.as_raw(), &mut time) == S_OK
    }
    unsafe fn volume(&self, percent: u32) {
        // Tests make no sound.
        let _ = self.e.SetMuted(cfg!(test) || percent == 0);
        let _ = self.e.SetVolume(percent.min(100) as f64 / 100.0);
    }
    unsafe fn copy(&self, last: &mut Bitmap, frame: &mut Option<Img>) -> Result<()> {
        let (mut w, mut h) = (0, 0);
        self.e.GetNativeVideoSize(Some(&mut w), Some(&mut h))?;
        if w == 0 || h == 0 {
            return Err(no_video());
        }
        if !matches!(last, Some(b) if (b.1, b.2) == (w, h)) {
            *last = Some((self.wic.CreateBitmap(w, h, &GUID_WICPixelFormat32bppBGRA, WICBitmapCacheOnLoad)?, w, h));
        }
        let bmp = &last.as_ref().unwrap().0;
        let dst = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
        self.e.TransferVideoFrame(bmp, None, &dst, None)?;
        // Use the memory of the last picture again.
        let mut px = frame.take().map(|f| f.px).unwrap_or_default();
        px.resize((w * h * 4) as usize, 0);
        bmp.CopyPixels(std::ptr::null(), w * 4, &mut px)?;
        *frame = Some(Img { w, h, px });
        Ok(())
    }
}

/// The start of a player in its own thread. The first one of a process loads many files of Windows, and the
/// window must not wait for the disk.
#[derive(Default)]
struct Start {
    engine: OnceLock<Engine>,
    wish: Mutex<Wish>,
    news: Condvar,
}

/// What the window wants before the player is there.
#[derive(Default)]
struct Wish {
    play: bool,
    volume: Option<u32>,
    quit: bool,
    failed: bool,
    /// The thread is at its end.
    over: bool,
    first: Option<Img>,
}

impl Start {
    /// Make the player and wait for its first picture. Then the window gets both.
    unsafe fn run(&self, path: &Path, hwnd: isize, msg: u32, fx: Louder) {
        let quit = || self.wish.lock().unwrap().quit;
        let mut first = None;
        let made = if quit() { Err(no_video()) } else { Engine::new(path, hwnd, msg, fx) };
        if let Ok(e) = &made {
            let mut since = None;
            // A clip can have sound but no picture. Then it does not wait for ever.
            while !quit() && !e.broken() && since.map_or(true, |t: std::time::Instant| t.elapsed().as_millis() < 1000) {
                if e.ready() {
                    since.get_or_insert_with(std::time::Instant::now);
                    if e.tick() && e.copy(&mut None, &mut first).is_ok() {
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
        }
        let mut w = self.wish.lock().unwrap();
        match made {
            Ok(e) if w.quit => {
                let _ = e.e.Shutdown();
            }
            Ok(e) => {
                if let Some(v) = w.volume {
                    e.volume(v);
                }
                if w.play {
                    let _ = e.e.Play();
                }
                w.first = first;
                let _ = self.engine.set(e);
            }
            Err(_) => w.failed = true,
        }
        w.over = true;
        drop(w);
        self.news.notify_all();
        if hwnd != 0 {
            let _ = PostMessageW(HWND(hwnd as *mut _), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// Plays one clip. Each picture is copied to memory, and the window draws it.
pub struct Player {
    start: Arc<Start>,
    bmp: Bitmap,
    /// The last complete picture. It stays until the next one is complete.
    pub frame: Option<Img>,
    /// The jump that runs now.
    to: Cell<Option<f64>>,
    /// When the player said that the jump is over, but no picture came yet.
    over: Cell<Option<std::time::Instant>>,
    /// The next jump. The player makes one jump at a time, so each one gives a picture.
    next: Cell<Option<f64>>,
    /// The jump that runs now is only a way around, see `seek`. Its picture is not shown.
    around: Cell<bool>,
    /// 1000 = the sound of the file.
    gain: Arc<AtomicU32>,
    parts: Arc<Parts>,
    tracks: Arc<Tracks>,
    path: PathBuf,
    loading: Cell<bool>,
}

impl Player {
    /// Returns at once. The player tells the window with `msg` when it is ready.
    pub fn open(path: &Path, hwnd: HWND, msg: u32) -> Player {
        let gain = Arc::new(AtomicU32::new(1000));
        let parts = Arc::new(Parts { level: [1000, 1000, 1000].map(AtomicU32::new), ..Default::default() });
        let tracks = Arc::new(Tracks::default());
        tracks.start(path);
        let start = Arc::new(Start::default());
        let (me, file, h) = (start.clone(), path.to_path_buf(), hwnd.0 as isize);
        let (g, p, t) = (gain.clone(), parts.clone(), tracks.clone());
        std::thread::spawn(move || unsafe {
            // No CoUninitialize: the player still needs COM after the end of this thread.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            me.run(&file, h, msg, Louder { gain: g, parts: p, tracks: t, ty: Default::default(), held: Default::default() });
        });
        Player { start, bmp: None, frame: None, to: Cell::new(None), over: Cell::new(None), next: Cell::new(None), around: Cell::new(false), gain, parts, tracks, path: path.to_path_buf(), loading: Cell::new(false) }
    }
    fn engine(&self) -> Option<&Engine> {
        self.start.engine.get()
    }
    /// End the player and wait until the file is free, also when the player is not ready yet.
    pub fn close(self) {
        let s = self.start.clone();
        drop(self);
        let w = s.wish.lock().unwrap();
        let _ = s.news.wait_timeout_while(w, std::time::Duration::from_secs(3), |w| !w.over);
    }
    pub unsafe fn ready(&self) -> bool {
        self.engine().map_or(false, |e| e.ready())
    }
    /// Windows cannot play this file.
    pub unsafe fn broken(&self) -> bool {
        self.engine().map_or_else(|| self.start.wish.lock().unwrap().failed, |e| e.broken())
    }
    pub unsafe fn len(&self) -> f64 {
        self.engine().map(|e| e.e.GetDuration()).filter(|d| d.is_finite()).unwrap_or(0.0)
    }
    /// The place in the clip. During a jump it is the place of the jump.
    pub unsafe fn pos(&self) -> f64 {
        self.next.get().or(self.to.get()).or_else(|| self.engine().map(|e| e.e.GetCurrentTime())).unwrap_or(0.0)
    }
    pub unsafe fn seek(&self, t: f64) {
        let Some(e) = self.engine().filter(|e| e.ready()) else {
            // The length is not known yet.
            return self.next.set(Some(t.max(0.0)));
        };
        // A little before the end: at the end itself there is no picture.
        let t = t.min(self.len() - 0.02).max(0.0);
        if self.to.get().is_some() {
            self.next.set(Some(t));
        } else {
            // Windows leaves out a jump of less than some 10 ms, so the picture would stay. Go away and come back.
            let near = (t - e.e.GetCurrentTime()).abs();
            if near < 0.015 && self.frame.is_some() && !self.playing() {
                if near < 0.0005 {
                    return;
                }
                let far = if t > 0.3 { t - 0.2 } else { t + 0.2 };
                self.to.set(Some(far));
                self.next.set(Some(t));
                self.over.set(None);
                self.around.set(true);
                let _ = e.e.SetCurrentTime(far);
                return;
            }
            self.to.set(Some(t));
            self.over.set(None);
            self.tracks.go(t);
            self.parts.sound.go(t);
            let _ = e.e.SetCurrentTime(t);
        }
    }
    /// A jump is not complete.
    pub fn seeking(&self) -> bool {
        self.to.get().is_some() || self.next.get().is_some()
    }
    /// The picture changes.
    pub unsafe fn moving(&self) -> bool {
        self.playing() || self.seeking() || (self.ready() && self.frame.is_none())
    }
    pub unsafe fn playing(&self) -> bool {
        self.engine().map_or_else(|| self.start.wish.lock().unwrap().play, |e| !e.e.IsPaused().as_bool() && !e.e.IsEnded().as_bool())
    }
    pub unsafe fn volume(&self, percent: u32) {
        let mut w = self.start.wish.lock().unwrap();
        match self.engine() {
            Some(e) => e.volume(percent),
            None => w.volume = Some(percent),
        }
    }
    /// Louder or quieter than the file. 1.0 = no change.
    pub fn gain(&self, g: f32) {
        self.gain.store((g * 1000.0) as u32, Ordering::Relaxed);
    }
    /// Get the separate sounds of the clip ready, so that `levels` works.
    pub unsafe fn load_parts(&self) {
        if !self.loading.replace(true) {
            self.parts.sound.go(self.pos());
            self.parts.sound.start_parts(&self.path);
        }
    }
    /// Game, voice and microphone. 1.0 = no change.
    pub fn levels(&self, v: [f32; 3]) {
        self.parts.level.iter().zip(v).for_each(|(l, v)| l.store((v * 1000.0) as u32, Ordering::Relaxed));
    }
    pub unsafe fn play(&self, on: bool) {
        let mut w = self.start.wish.lock().unwrap();
        match self.engine() {
            Some(e) => drop(if on { e.e.Play() } else { e.e.Pause() }),
            None => w.play = on,
        }
    }
    /// Take the next picture when there is one. During a jump the player has only black, so the last picture stays.
    pub unsafe fn update(&mut self) -> bool {
        let start = self.start.clone();
        let Some(e) = start.engine.get().filter(|e| e.ready()) else { return false };
        let first = start.wish.lock().unwrap().first.take();
        let came = first.is_some();
        if came {
            self.frame = first;
        }
        let new = e.tick();
        if e.e.IsSeeking().as_bool() {
            return came;
        }
        let around = self.around.get();
        let done = new;
        let new = came | (new && !around && e.copy(&mut self.bmp, &mut self.frame).is_ok());
        // Where a clip has sound but no picture, the jump ends without a new picture.
        let late = self.to.get().is_some() && self.over.get().map_or_else(|| { self.over.set(Some(std::time::Instant::now())); false }, |o| o.elapsed().as_millis() > 250);
        if new || (around && done) || late || self.to.get().is_none() {
            self.to.set(None);
            self.around.set(false);
            if let Some(t) = self.next.take() {
                self.seek(t);
            }
        }
        new
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        unsafe {
            self.parts.sound.quit();
            self.tracks.quit();
            // Without an engine the thread sees `quit` and ends the player itself.
            let mut w = self.start.wish.lock().unwrap();
            w.quit = true;
            if let Some(e) = self.engine() {
                let _ = e.e.Shutdown();
            }
        }
    }
}

pub unsafe fn data_object(path: &Path) -> Result<IDataObject> {
    shell_item(path)?.BindToHandler(None, &BHID_DataObject)
}

/// A file in the recycle bin, with its old place.
pub type Binned = (PathBuf, IShellItem);

/// Windows tells here where a deleted file is in the recycle bin.
#[implement(IFileOperationProgressSink)]
struct Bin {
    out: std::rc::Rc<RefCell<Vec<Binned>>>,
    /// Never delete a file for ever: a drive without a recycle bin, or a file that is too large for it.
    safe: bool,
    /// The files that stay because of `safe`.
    stay: std::rc::Rc<RefCell<Vec<PathBuf>>>,
}

#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for Bin_Impl {
    fn PostDeleteItem(&self, _: u32, item: Option<&IShellItem>, hr: HRESULT, new: Option<&IShellItem>) -> Result<()> {
        if let (true, Some(item), Some(new)) = (hr.is_ok(), item, new) {
            if let Some(p) = unsafe { place(item) } {
                self.out.borrow_mut().push((p, new.clone()));
            }
        }
        Ok(())
    }
    fn StartOperations(&self) -> Result<()> { Ok(()) }
    fn FinishOperations(&self, _: HRESULT) -> Result<()> { Ok(()) }
    fn PreRenameItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR) -> Result<()> { Ok(()) }
    fn PostRenameItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR, _: HRESULT, _: Option<&IShellItem>) -> Result<()> { Ok(()) }
    fn PreMoveItem(&self, _: u32, _: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR) -> Result<()> { Ok(()) }
    /// A file that comes back: the first part is empty.
    fn PostMoveItem(&self, _: u32, _: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR, hr: HRESULT, new: Option<&IShellItem>) -> Result<()> {
        if let (true, Some(new)) = (hr.is_ok(), new) {
            self.out.borrow_mut().push((PathBuf::new(), new.clone()));
        }
        Ok(())
    }
    fn PreCopyItem(&self, _: u32, _: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR) -> Result<()> { Ok(()) }
    fn PostCopyItem(&self, _: u32, _: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR, _: HRESULT, _: Option<&IShellItem>) -> Result<()> { Ok(()) }
    fn PreDeleteItem(&self, flags: u32, item: Option<&IShellItem>) -> Result<()> {
        // Windows tells here if the file goes to the recycle bin.
        if self.safe && flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
            self.stay.borrow_mut().extend(item.and_then(|i| unsafe { place(i) }));
            return Err(E_ABORT.into());
        }
        Ok(())
    }
    fn PreNewItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR) -> Result<()> { Ok(()) }
    fn PostNewItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR, _: &PCWSTR, _: u32, _: HRESULT, _: Option<&IShellItem>) -> Result<()> { Ok(()) }
    fn UpdateProgress(&self, _: u32, _: u32) -> Result<()> { Ok(()) }
    fn ResetTimer(&self) -> Result<()> { Ok(()) }
    fn PauseTimer(&self) -> Result<()> { Ok(()) }
    fn ResumeTimer(&self) -> Result<()> { Ok(()) }
}

unsafe fn place(i: &IShellItem) -> Option<PathBuf> {
    let n = i.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
    let p = n.to_string().ok();
    CoTaskMemFree(Some(n.0 as *const _));
    p.map(PathBuf::from)
}

unsafe fn file_operation(flags: FILEOPERATION_FLAGS) -> Result<IFileOperation> {
    let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
    op.SetOperationFlags(flags | FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI)?;
    Ok(op)
}

/// Free bytes at the place of this folder.
pub fn free_space(folder: &Path) -> Option<u64> {
    let p = folder.ancestors().find(|p| p.is_dir())?;
    let (name, mut free) = (wide(&p.display().to_string()), 0u64);
    unsafe { windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(PCWSTR(name.as_ptr()), Some(&mut free), None, None).ok().map(|_| free) }
}

/// Move files to the recycle bin. Gives those that `restore` can bring back, and those that stay because of `safe`.
/// `safe`: a file that cannot go to the recycle bin stays. Without it, Windows deletes such a file.
pub unsafe fn recycle(paths: &[PathBuf], safe: bool) -> (Vec<Binned>, Vec<PathBuf>) {
    if safe && paths.len() > 1 {
        // One file that must stay does not stop the others.
        let mut all = (vec![], vec![]);
        for p in paths {
            let (gone, stay) = recycle(std::slice::from_ref(p), true);
            all.0.extend(gone);
            all.1.extend(stay);
        }
        return all;
    }
    // One for each file: Windows can write the same path in another way (`RUNNER~1`), and the caller knows only its own.
    let sinks: Vec<_> = paths.iter().map(|_| (std::rc::Rc::new(RefCell::new(Vec::<Binned>::new())), std::rc::Rc::new(RefCell::new(vec![])))).collect();
    let run = || -> Result<()> {
        let op = file_operation(FOFX_RECYCLEONDELETE)?;
        for (p, (out, stay)) in paths.iter().zip(&sinks) {
            if let Ok(i) = shell_item(p) {
                let sink: IFileOperationProgressSink = Bin { out: out.clone(), safe, stay: stay.clone() }.into();
                op.DeleteItem(&i, &sink)?;
            }
        }
        op.PerformOperations()
    };
    if let Err(e) = run() {
        eprintln!("recycle: {e}");
    }
    let gone = paths.iter().zip(&sinks).flat_map(|(p, s)| s.0.take().into_iter().map(|b| (p.clone(), b.1))).collect();
    (gone, paths.iter().zip(&sinks).filter(|(_, s)| !s.1.borrow().is_empty()).map(|(p, _)| p.clone()).collect())
}

/// Bring files back from the recycle bin to their old places. Gives the place of each one now: when another file has
/// the old name, Windows gives a new one. None: it did not come back.
pub unsafe fn restore(files: &[Binned]) -> Vec<Option<PathBuf>> {
    let outs: Vec<_> = files.iter().map(|_| std::rc::Rc::new(RefCell::new(Vec::<Binned>::new()))).collect();
    let run = || -> Result<()> {
        let op = file_operation(FOF_RENAMEONCOLLISION)?;
        for ((p, i), out) in files.iter().zip(&outs) {
            let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { continue };
            // The folder of a game can be gone when it was empty.
            let _ = std::fs::create_dir_all(dir);
            let name = wide(&name.to_string_lossy());
            let sink: IFileOperationProgressSink = Bin { out: out.clone(), safe: false, stay: Default::default() }.into();
            op.MoveItem(i, &shell_item(dir)?, PCWSTR(name.as_ptr()), &sink)?;
        }
        op.PerformOperations()
    };
    let bin: Vec<Option<PathBuf>> = files.iter().map(|f| place(&f.1)).collect();
    if let Err(e) = run() {
        eprintln!("restore: {e}");
    }
    // Windows leaves its note about the old place (`$I...` for the file `$R...`). Without the file it is of no use.
    for r in bin.into_iter().flatten().filter(|r| !r.exists()) {
        if let Some(n) = r.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix("$R")) {
            let _ = std::fs::remove_file(r.with_file_name(format!("$I{n}")));
        }
    }
    let now = |o: &RefCell<Vec<Binned>>| o.borrow().first().and_then(|n| place(&n.1)).filter(|p| p.exists());
    // The same name is the old place, also when Windows writes the folder in another way.
    files.iter().zip(&outs).map(|(f, o)| now(o).map(|p| if p.file_name() == f.0.file_name() { f.0.clone() } else { p })).collect()
}

/// The mouse carries a file to another program. No picture goes with it, only the normal mouse pointer.
#[implement(IDropSource)]
struct Carry;

#[allow(non_snake_case)]
impl IDropSource_Impl for Carry_Impl {
    fn QueryContinueDrag(&self, esc: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if esc.as_bool() || keys.contains(MK_RBUTTON) {
            DRAGDROP_S_CANCEL
        } else if !keys.contains(MK_LBUTTON) {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }
    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

pub unsafe fn carry(path: &Path) {
    if let Ok(d) = data_object(path) {
        let mut done = DROPEFFECT_NONE;
        let _ = DoDragDrop(&d, &IDropSource::from(Carry), DROPEFFECT_COPY, &mut done);
    }
}

pub unsafe fn show_in_folder(path: &Path) {
    let arg = wide(&format!("/select,\"{}\"", path.display()));
    ShellExecuteW(None, w!("open"), w!("explorer.exe"), PCWSTR(arg.as_ptr()), None, windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blocks of sound that went through `Louder`.
    pub static LOUD: AtomicU32 = AtomicU32::new(0);
    /// Time, sound before the change, sound after it.
    pub static HEARD: Mutex<Vec<(f64, Vec<f32>, Vec<f32>)>> = Mutex::new(vec![]);

    /// How loud are the three test tones in some samples (every second one is taken)?
    fn tones(v: &[f32]) -> [f32; 3] {
        crate::cut::tests::TONES.map(|f| {
            let (mut a, mut b) = (0f32, 0f32);
            let n = v.len() / 2;
            for i in 0..n {
                let (s, c) = (i as f32 * f * std::f32::consts::TAU / 48000.0).sin_cos();
                (a, b) = (a + v[i * 2] * s, b + v[i * 2] * c);
            }
            ((a * a + b * b).sqrt() * 2.0 / n as f32 * 100.0).round() / 100.0
        })
    }

    /// Which sound track does Windows play? Prints the tones of each file in OPENCLIP_TEST_FILES.
    #[test]
    #[ignore]
    fn played_track() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            for f in std::env::var("OPENCLIP_TEST_FILES").unwrap().split(';') {
                let mut p = Player::open(Path::new(f), HWND::default(), 0);
                let t = std::time::Instant::now();
                while t.elapsed().as_millis() < 1500 && HEARD.lock().unwrap().len() < 6 {
                    if p.ready() {
                        p.play(true);
                    }
                    p.update();
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                drop(p);
                let v: Vec<f32> = std::mem::take(&mut *HEARD.lock().unwrap()).iter().skip(1).flat_map(|x| x.1.clone()).take(19200).collect();
                println!("{}: player {:?}, reader {:?}", Path::new(f).file_name().unwrap().to_string_lossy(), tones(&v), tones(&pcm(Path::new(f), 0.0, 1.0).unwrap()[48000..67200]));
            }
        }
    }

    /// Files with several sound tracks from other programs, made with tones of 440 Hz and 3000 Hz: a mix with its
    /// parts, only the parts, and one track. All tones must be there once, also after a jump and over the end of a piece.
    #[test]
    #[ignore]
    fn all_tracks_play() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            for f in std::env::var("OPENCLIP_TEST_FILES").unwrap().split(';') {
                let t = std::time::Instant::now();
                let which = tracks_to_play(Path::new(f), &|| true).unwrap();
                println!("{f}: tracks {which:?} after {} ms", t.elapsed().as_millis());
                let mut all = vec![];
                let mut p = Player::open(Path::new(f), HWND::default(), 0);
                while !p.ready() || p.frame.is_none() {
                    p.update();
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                for at in [0.0, 5.0, 9.6] {
                    p.seek(at);
                    while p.seeking() {
                        p.update();
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    HEARD.lock().unwrap().clear();
                    p.play(true);
                    let t = std::time::Instant::now();
                    while t.elapsed().as_millis() < 1200 {
                        p.update();
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    p.play(false);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    let h = std::mem::take(&mut *HEARD.lock().unwrap());
                    let h = &h[2.min(h.len())..];
                    let v = |k: usize| h.iter().flat_map(|x| if k == 0 { x.1.clone() } else { x.2.clone() }).take(48000).collect::<Vec<f32>>();
                    let (was, now) = (v(0), v(1));
                    // How equal is the sound to each track of the file, in the order of Windows? 1 = the same.
                    let equal = |x: &[f32]| (0..8).filter_map(|i| {
                        let y = pcm_of(Path::new(f), i, h.first()?.0, h[0].0 + 0.5).ok()?;
                        let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f32>();
                        let n = x.len().min(y.len());
                        Some((i, (dot(&x[..n], &y[..n]) / (dot(&x[..n], &x[..n]) * dot(&y[..n], &y[..n])).sqrt() * 100.0).round() / 100.0))
                    }).collect::<Vec<_>>();
                    println!("   from {at}: {} blocks, Windows {:?} {:?}, OpenClip {:?} {:?}", h.len(), tones(&was), equal(&was), tones(&now), equal(&now));
                    all.push(tones(&now));
                }
                drop(p);
                if std::env::var("OPENCLIP_TEST_TONES").is_ok() {
                    let high = if f.contains("one") { 0.0 } else { 0.09 };
                    assert!(all.len() == 3 && all.iter().all(|t| (t[0] - 0.09).abs() < 0.02 && (t[2] - high).abs() < 0.02), "{all:?}");
                }
            }
        }
    }

    /// A clip with three tones: play it with other levels, jump, and save it with other levels.
    #[test]
    #[ignore]
    fn parts_change() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let dir = PathBuf::from(std::env::var("OPENCLIP_TEST_OUT").unwrap());
            let clip = dir.join("three tones.mp4");
            // Else the new one gets another name.
            let _ = std::fs::remove_file(&clip);
            crate::cut::tests::clip_with_parts(&clip);
            assert_eq!(crate::cut::parts(&clip).0, [true; 3]);
            let mut p = Player::open(&clip, HWND::default(), 0);
            let t = std::time::Instant::now();
            p.load_parts();
            while !p.parts.sound.on() || !p.ready() {
                p.update();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            println!("parts ready after {} ms", t.elapsed().as_millis());
            // Almost no change: the sound from the parts must be equal to the mix of the file, also after jumps.
            for (at, level) in [(0.0, [0.998; 3]), (9.3, [0.998; 3]), (4.21, [0.998; 3]), (6.0, [0.5, 0.0, 1.0])] {
                p.seek(at);
                p.levels(level);
                while p.seeking() {
                    p.update();
                    std::thread::sleep(std::time::Duration::from_millis(4));
                }
                HEARD.lock().unwrap().clear();
                p.play(true);
                let t = std::time::Instant::now();
                while t.elapsed().as_millis() < 900 {
                    p.update();
                    std::thread::sleep(std::time::Duration::from_millis(4));
                }
                p.play(false);
                std::thread::sleep(std::time::Duration::from_millis(100));
                let h = std::mem::take(&mut *HEARD.lock().unwrap());
                let (mut d, mut all, mut n) = (0f32, 0f32, 0);
                for (_, a, b) in h.iter().skip(2) {
                    d += a.iter().zip(b).map(|(x, y)| (x - y).powi(2)).sum::<f32>();
                    all += a.iter().map(|x| x * x).sum::<f32>();
                    n += a.len();
                }
                let after: Vec<f32> = h.iter().skip(2).flat_map(|x| x.2.clone()).take(19200).collect();
                println!("from {at}: {} blocks from {:.3} s, loudness {:.3}, difference {:.4}, tones {:?}", h.len(), h[2].0, (all / n as f32).sqrt(), (d / n as f32).sqrt(), tones(&after));
                if level[1] > 0.0 {
                    assert!((d / all).sqrt() < 0.05);
                } else {
                    let t = tones(&after);
                    assert!((t[0] - 0.09).abs() < 0.015 && t[1] < 0.01 && (t[2] - 0.18).abs() < 0.015);
                }
            }
        }
    }

    /// Save the clip with three tones: other levels, one sound, only the mix, and several parts of the timeline.
    #[test]
    #[ignore]
    fn save_the_parts() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let dir = std::env::temp_dir().join(format!("openclip parts {}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let clip = dir.join("three tones.mp4");
            crate::cut::tests::clip_with_parts(&clip);
            let some = |v: &[f32]| tones(&v[48000..67200]);
            for (how, want, left) in [
                (Sound { gain: 1.5, parts: [0.5, 0.0, 1.0], only_mix: false, ..Sound::SAME }, [0.14, 0.0, 0.27], [true, false, true]),
                (Sound { gain: 1.0, parts: [0.0, 1.0, 0.0], only_mix: false, ..Sound::SAME }, [0.0, 0.18, 0.0], [false; 3]),
                (Sound { gain: 1.0, parts: [1.0, 1.0, 0.25], only_mix: true, ..Sound::SAME }, [0.18, 0.18, 0.05], [false; 3]),
                (Sound::SAME, [0.18; 3], [true; 3]),
            ] {
                // One part, and three that are as long together.
                for some_parts in [&[(3.3, 7.7)][..], &[(2.2, 2.7), (4.0, 5.9), (6.0, 8.0)]] {
                    let out = dir.join("changed.mp4");
                    let t = std::time::Instant::now();
                    assert_eq!(make_cut(&clip, &out, some_parts, &how).unwrap().len(), some_parts.len());
                    let ms = t.elapsed().as_millis();
                    assert_eq!(crate::cut::parts(&out).0, left);
                    let mix = some(&pcm(&out, 0.0, 4.4).unwrap());
                    let each: Vec<_> = (0..3).filter(|i| left[*i]).map(|i| {
                        let one = dir.join("one.part");
                        let at = crate::cut::take_part(&out, &one, i, 0.0, 4.4).unwrap();
                        some(&pcm(&one, at, at + 4.4).unwrap())
                    }).collect();
                    println!("{how:?}: {ms} ms, mix {mix:?}, parts {each:?}");
                    assert!(mix.iter().zip(want).all(|(a, b)| (a - b).abs() < 0.025));
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Save over the old clip. When the new one cannot take its place, the old one stays as it was.
    #[test]
    fn overwrite() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let dir = std::env::temp_dir().join(format!("openclip over {}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let clip = dir.join("clip.mp4");
            // Windows cannot decode this one, so the check of the picture says no.
            std::fs::write(&clip, vec![5u8; 5000]).unwrap();
            assert!(trim(&clip, &[(0.0, 1.0)], &Sound::SAME, true).is_err());
            assert_eq!(std::fs::read(&clip).unwrap(), vec![5u8; 5000]);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// The same with a real clip: OPENCLIP_TEST_FILE. The old clip goes to the recycle bin.
    #[test]
    #[ignore]
    fn overwrite_a_clip() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let dir = std::env::temp_dir().join(format!("openclip over {}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let clip = dir.join("clip 1.5.mp4");
            std::fs::copy(std::env::var("OPENCLIP_TEST_FILE").unwrap(), &clip).unwrap();
            crate::games::set(&clip, "PEAK").unwrap();
            // Another program reads the old clip, and Windows cannot rename it.
            let open = std::fs::File::open(&clip).unwrap();
            let held = std::os::windows::fs::OpenOptionsExt::share_mode(&mut std::fs::File::options(), 3).read(true).open(&clip).unwrap();
            let before = std::fs::read(&clip).unwrap();
            assert!(trim(&clip, &[(1.0, 3.0)], &Sound::SAME, true).is_err());
            assert!(std::fs::read(&clip).unwrap() == before && std::fs::read_dir(&dir).unwrap().count() == 1);
            drop((open, held));
            // Another file takes the name of the new clip while the cut runs.
            let (d, other) = (dir.clone(), dir.join("clip 1.5 cut.mp4"));
            let o = other.clone();
            let thief = std::thread::spawn(move || {
                while !std::fs::read_dir(&d).unwrap().flatten().any(|e| e.path().extension().map_or(false, |x| x != "mp4")) {
                    std::thread::yield_now();
                }
                std::fs::write(&o, "other").unwrap();
            });
            let new = trim(&clip, &[(1.0, 3.0)], &Sound::SAME, false).unwrap();
            thief.join().unwrap();
            assert!(new == dir.join("clip 1.5 cut 2.mp4") && std::fs::read(&other).unwrap() == b"other", "{new:?}");
            std::fs::remove_file(&new).unwrap();
            std::fs::remove_file(&other).unwrap();
            assert_eq!(trim(&clip, &[(1.0, 3.0)], &Sound::SAME, true).unwrap(), clip);
            assert!((seconds(&clip).unwrap() - 2.0).abs() < 0.05);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
            assert_eq!(crate::games::label(&clip).as_deref(), Some("PEAK"));
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// To the recycle bin and back: the same file with its label and time. Only with files that this test makes.
    #[test]
    fn bin_and_back() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            let dir = std::env::temp_dir().join(format!("openclip bin {}", std::process::id())).join("Game");
            std::fs::create_dir_all(&dir).unwrap();
            let files = [dir.join("one.mp4"), dir.join("two.mp4")];
            for (i, f) in files.iter().enumerate() {
                std::fs::write(f, vec![i as u8 + 1; 1000]).unwrap();
                crate::games::set(f, "PEAK").unwrap();
            }
            let time = std::fs::metadata(&files[1]).unwrap().modified().unwrap();
            let t = std::time::Instant::now();
            let (bin, stay) = recycle(&files, true);
            assert!(stay.is_empty());
            println!("delete {} ms", t.elapsed().as_millis());
            assert!(bin.len() == 2 && files.iter().all(|f| !f.exists()));
            let inside = |i: &IShellItem| PathBuf::from(i.GetDisplayName(SIGDN_FILESYSPATH).unwrap().to_string().unwrap());
            let r = inside(&bin[0].1);
            let info = r.with_file_name(r.file_name().unwrap().to_string_lossy().replacen("$R", "$I", 1));
            assert!(r.exists() && info.exists() && info != r, "{r:?}");
            // Its folder is gone too.
            std::fs::remove_dir(&dir).unwrap();
            let t = std::time::Instant::now();
            assert_eq!(restore(&bin), files.clone().map(Some));
            println!("restore {} ms", t.elapsed().as_millis());
            assert_eq!(std::fs::read(&files[1]).unwrap(), vec![2; 1000]);
            assert_eq!(std::fs::metadata(&files[1]).unwrap().modified().unwrap(), time);
            assert_eq!(crate::games::of(&files[0], dir.parent().unwrap()).as_deref(), Some("PEAK"));
            assert!(!r.exists() && !info.exists(), "something is left in the recycle bin");
            // Another file took the name: the old one gets a new name, and we know it.
            let (bin, _) = recycle(&files[..1], true);
            std::fs::write(&files[0], "other").unwrap();
            let back = restore(&bin)[0].clone().unwrap();
            assert!(back != files[0] && std::fs::read(&back).unwrap() == vec![1; 1000], "{back:?}");
            assert_eq!(std::fs::read(&files[0]).unwrap(), b"other");
            std::fs::remove_file(back).unwrap();
            files.iter().for_each(|f| std::fs::remove_file(f).unwrap());
            let _ = std::fs::remove_dir(&dir);
            let _ = std::fs::remove_dir(dir.parent().unwrap());
            // Clips on a place without a recycle bin.
            if let Ok(d) = std::env::var("OPENCLIP_TEST_NO_BIN") {
                let two = [PathBuf::from(&d).join("a.mp4"), PathBuf::from(&d).join("b.mp4")];
                two.iter().for_each(|f| std::fs::write(f, "x").unwrap());
                let (gone, stay) = recycle(&two, true);
                assert!(gone.is_empty() && stay == two && two.iter().all(|f| f.exists()), "{stay:?}");
                assert!(recycle(&two, false).0.is_empty() && two.iter().all(|f| !f.exists()));
                println!("no recycle bin: ok");
            }
        }
    }

    /// Time of the thumbnails in OPENCLIP_TEST_CLIPS, one after the other and with three workers.
    #[test]
    #[ignore]
    fn thumb_time() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let v = scan(Path::new(&std::env::var("OPENCLIP_TEST_CLIPS").unwrap()));
            let mut ms: Vec<u128> = vec![];
            let mut size = (0, 0);
            for c in &v {
                let t = std::time::Instant::now();
                let i = thumb(&c.path, 336).0;
                ms.push(t.elapsed().as_micros() / 100);
                size = i.map_or(size, |i| (i.w, i.h));
            }
            let total: u128 = ms.iter().sum();
            println!("thumbs: {} clips, {} ms together, first {:?} (0.1 ms), size {size:?}", v.len(), total / 10, &ms[..8.min(ms.len())]);
            let next = Arc::new(AtomicU32::new(0));
            let t = std::time::Instant::now();
            let v = Arc::new(v.into_iter().map(|c| c.path).collect::<Vec<_>>());
            let hs: Vec<_> = (0..3).map(|_| {
                let (v, next) = (v.clone(), next.clone());
                std::thread::spawn(move || {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    while let Some(p) = v.get(next.fetch_add(1, Ordering::Relaxed) as usize) {
                        let _ = thumb(p, 336);
                    }
                })
            }).collect();
            hs.into_iter().for_each(|h| h.join().unwrap());
            println!("thumbs: three workers {} ms", t.elapsed().as_millis());
        }
    }

    /// The effect for louder sound must get the sound of the player. The output is muted.
    #[test]
    #[ignore]
    fn louder_gets_sound() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let mut p = Player::open(Path::new(&std::env::var("OPENCLIP_TEST_FILE").unwrap()), HWND::default(), 0);
            p.gain(1.6);
            let t = std::time::Instant::now();
            let mut on = false;
            while t.elapsed().as_millis() < 2500 {
                if p.ready() && !on {
                    on = true;
                    p.play(true);
                }
                p.update();
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            println!("louder: {} blocks, at {:.2} s, picture {}, error {}", LOUD.load(Ordering::Relaxed), p.pos(), p.frame.is_some(), p.broken());
            assert!(LOUD.load(Ordering::Relaxed) > 10 && p.pos() > 1.0);
        }
    }

    /// After a jump the picture must be the one at that time, and never black in between.
    /// Files: OPENCLIP_TEST_FILES, with `;` between them.
    #[test]
    #[ignore]
    fn seek_shows_the_right_picture() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            for f in std::env::var("OPENCLIP_TEST_FILES").unwrap().split(';') {
                let path = Path::new(f);
                let t0 = std::time::Instant::now();
                let mut p = Player::open(path, HWND::default(), 0);
                let opened = t0.elapsed().as_millis();
                let wait = |p: &mut Player, black: &mut u32| {
                    let t = std::time::Instant::now();
                    while (p.frame.is_none() || p.seeking()) && t.elapsed().as_secs() < 5 {
                        if p.update() {
                            let i = p.frame.as_ref().unwrap();
                            *black += (small(&i.px, i.w as usize, i.h as usize).iter().all(|v| *v < 8)) as u32;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(4));
                    }
                    t.elapsed().as_millis()
                };
                let mut black = 0;
                let first = wait(&mut p, &mut black);
                let mut out = vec![];
                for part in [0.13, 0.62, 0.35, 0.36, 0.9, 0.999] {
                    let t = p.len() * part;
                    p.seek(t);
                    let ms = wait(&mut p, &mut black);
                    let i = p.frame.as_ref().unwrap();
                    let now = small(&i.px, i.w as usize, i.h as usize);
                    let t = t.min(p.len() - 0.02);
                    out.push(format!("{t:.2}s {ms}ms {:.1}/{:.1}", differ(&now, &exact(path, t).unwrap()), differ(&now, &exact(path, (t - 1.0).max(0.0)).unwrap())));
                }
                // A fast drag: 40 places in 0.6 s. How many pictures come?
                let mut n = 0;
                for k in 0..40 {
                    p.seek(p.len() * (0.2 + 0.01 * k as f64));
                    for _ in 0..4 {
                        n += p.update() as u32;
                        std::thread::sleep(std::time::Duration::from_millis(4));
                    }
                }
                wait(&mut p, &mut black);
                let t1 = std::time::Instant::now();
                drop(p);
                println!("{}: open {opened} ms, first picture {first} ms, close {} ms, black {black}, drag {n} pictures\n   jumps (difference to the right picture / to 1 s before): {}", path.file_name().unwrap().to_string_lossy(), t1.elapsed().as_millis(), out.join(", "));
                let t = std::time::Instant::now();
                let l = levels(path, 300, &|| true).unwrap_or_default();
                let a = t.elapsed().as_millis();
                let k = frames(path, 12, 160).map_or(0, |v| v.len());
                println!("   {} levels in {a} ms, {k} pictures in {} ms", l.len(), t.elapsed().as_millis() - a);
            }
        }
    }

    /// Small jumps: which time does the player give, and is the picture a new one?
    #[test]
    #[ignore]
    fn small_steps() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let f = std::env::var("OPENCLIP_TEST_FILES").unwrap();
            let mut p = Player::open(Path::new(&f), HWND::default(), 0);
            let mut was = vec![];
            let go = |p: &mut Player, was: &mut Vec<u8>, what: &str| {
                let t = std::time::Instant::now();
                let mut line = String::new();
                while (p.frame.is_none() || p.seeking()) && t.elapsed().as_secs() < 3 {
                    let new = p.update();
                    if let Some(e) = p.engine().filter(|_| line.len() < 300) {
                        line += &format!(" {}:{:.4}{}{}", t.elapsed().as_millis(), e.e.GetCurrentTime(), if e.e.IsSeeking().as_bool() { "s" } else { "" }, if new { "N" } else { "" });
                    }
                    std::thread::sleep(std::time::Duration::from_millis(8));
                }
                let px = &p.frame.as_ref().unwrap().px;
                println!("{what}: {} ms, at {:.4}, other picture {} |{line}", t.elapsed().as_millis(), p.pos(), *px != *was);
                *was = px.to_vec();
            };
            go(&mut p, &mut was, "open");
            p.seek(4.9958);
            go(&mut p, &mut was, "4.9958");
            for i in 1..=3 {
                p.seek((299.0 + i as f64 + 0.15) / 60.0);
                go(&mut p, &mut was, &format!("+{i}"));
            }
            // One picture of 120 in a second, and less.
            for i in 1..=4 {
                p.seek(5.0 + i as f64 / 120.0);
                go(&mut p, &mut was, &format!("120: {i}"));
                assert!((p.pos() - 5.0 - i as f64 / 120.0).abs() < 0.001);
            }
        }
    }

    /// Cut each file in OPENCLIP_TEST_FILES to OPENCLIP_TEST_OUT, with and without another volume.
    #[test]
    #[ignore]
    fn cut_keeps_the_picture() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let out = PathBuf::from(std::env::var("OPENCLIP_TEST_OUT").unwrap());
            for (n, f) in std::env::var("OPENCLIP_TEST_FILES").unwrap().split(';').enumerate() {
                let path = Path::new(f);
                // Windows does not know the length of a file in pieces. Such a test file has 6 s.
                let len = seconds(path).ok().filter(|l| *l > 0.0).unwrap_or(6.0);
                let (a, b) = (len * 0.37, if n % 2 == 1 { len } else { len * 0.71 });
                for gain in [1.0, 2.0] {
                    let how = Sound { gain, ..Sound::SAME };
                    let new = out.join(format!("{n} gain {gain}.mp4"));
                    let t = std::time::Instant::now();
                    let r = make_cut(path, &new, &[(a, b)], &how);
                    let ms = t.elapsed().as_millis();
                    let ok = r.as_ref().is_ok_and(|j| same_pictures(path, &new, j));
                    let first = exact(&new, 0.02).map_or(-1.0, |p| differ(&p, &exact(path, a + 0.02).unwrap()));
                    println!("{ok} {} {a:.3}-{b:.3} gain {gain}: {:?}, {ms} ms + check {} ms, length {:.3} want {:.3}, first picture differs {first:.1}", path.file_name().unwrap().to_string_lossy(), r.err().map(|e| e.message()), t.elapsed().as_millis() - ms, seconds(&new).unwrap_or(0.0), b - a);
                    let at: Vec<String> = [0.3, 1.0, 1.7].iter().map(|t| format!("{:.1}", exact(&new, *t).map_or(-1.0, |p| differ(&p, &exact(path, a + t).unwrap())))).collect();
                    println!("   difference at 0.3, 1.0 and 1.7 s: {}", at.join(", "));
                    if ok {
                        let max = |v: Vec<f32>| v.iter().fold(0f32, |a, b| a.max(b.abs()));
                        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
                        let (x, y) = (pcm(path, a, b), pcm(&new, 0.0, b - a));
                        if let (Ok(x), Ok(y)) = (x, y) {
                            println!("   sound: mean {:.4} -> {:.4}, top {:.3} -> {:.3}", rms(&x), rms(&y), max(x), max(y));
                        }
                    }
                }
            }
        }
    }

    /// The pictures of the files carry their number as ten bars at the top. Prints which picture Windows shows when,
    /// in each file of OPENCLIP_TEST_FILES and in cuts of it, as `name|start|time:number ...`.
    #[test]
    #[ignore]
    fn numbered_pictures() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let out = PathBuf::from(std::env::var("OPENCLIP_TEST_OUT").unwrap());
            let show = |p: &Path, name: &str, a: f64| {
                let mut v = vec![];
                let r = pictures(p, 0.0, 1e9, &mut |t, px| {
                    let n: usize = (0..10).map(|b| ((px[64 + b * 64 / 10 + 3] > 128) as usize) << b).sum();
                    v.push(format!("{t:.4}:{n}"));
                });
                println!("\n{name}|{a}|{}{}", v.join(" "), r.map_or_else(|e| e.message(), |_| String::new()));
            };
            for f in std::env::var("OPENCLIP_TEST_FILES").unwrap().split(';') {
                let (path, name) = (Path::new(f), Path::new(f).file_name().unwrap().to_string_lossy());
                show(path, &name, -1.0);
                // The last ones have several parts: a hole, a part before the next keyframe, and three parts.
                let more = [vec![(0.0, 2.0), (4.0, 7.0)], vec![(1.3, 1.7), (3.35, 3.8), (6.1, 1e9)], vec![(0.5, 1.5), (1.75, 5.0167), (7.9, 9.0)]];
                for parts in [0.0, 1.0, 3.35, 5.0167, 7.9].map(|a| vec![(a, a + 3.0)]).into_iter().chain(more) {
                    let a = parts[0].0;
                    let label = parts.iter().map(|p| format!("{}-{}", p.0, p.1)).collect::<Vec<_>>().join("+");
                    let new = out.join(format!("{name} {label}.mp4"));
                    match make_cut(path, &new, &parts, &Sound::SAME) {
                        Ok(t) => {
                            println!("\ncheck {name} {label}: {}", same_pictures(path, &new, &t));
                            show(&new, &format!("{name} {label}"), a);
                        }
                        Err(e) => println!("\ncheck {name} {label}: {}", e.message()),
                    }
                }
            }
        }
    }

    #[test]
    #[ignore]
    fn compare() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let f = std::env::var("OPENCLIP_TEST_FILES").unwrap();
            let v: Vec<&str> = f.split(';').collect();
            let a: f64 = v[2].parse().unwrap();
            for t in [0.02, 0.7, 2.1, 3.1, 4.1, 5.1, 5.2, 6.1, 9.1] {
                let clock = std::time::Instant::now();
                let x = exact(Path::new(v[0]), a + t).unwrap();
                let ms = clock.elapsed().as_millis();
                let r: Vec<String> = [-0.0167, 0.0, 0.0167].iter().map(|d| exact(Path::new(v[1]), t + d).map_or("err".into(), |y| format!("{:.1}", differ(&x, &y)))).collect();
                println!("cmp {t}: {} ({ms} ms for one)", r.join(" "));
            }
        }
    }

    #[test]
    #[ignore]
    fn streams() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            for f in std::env::var("OPENCLIP_TEST_FILES").unwrap().split(';') {
                let t = wide(f);
                let mut attr = None;
                MFCreateAttributes(&mut attr, 1).unwrap();
                let rd = MFCreateSourceReaderFromURL(PCWSTR(t.as_ptr()), None).unwrap();
                let mut src: Option<IMFMediaSource> = None;
                rd.GetServiceForStream(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &windows::core::GUID::zeroed(), &IMFMediaSource::IID, &mut src as *mut _ as *mut _).unwrap();
                let pd = src.unwrap().CreatePresentationDescriptor().unwrap();
                for i in 0..pd.GetStreamDescriptorCount().unwrap() {
                    let (mut on, mut sd) = (BOOL(0), None);
                    pd.GetStreamDescriptorByIndex(i, &mut on, &mut sd).unwrap();
                    let sd = sd.unwrap();
                    print!("[{i}: id {} video {}] ", sd.GetStreamIdentifier().unwrap(), sd.GetMediaTypeHandler().unwrap().GetMajorType().unwrap() == MFMediaType_Video);
                }
                rd.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false).unwrap();
                rd.SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true).unwrap();
                for at in [0.0, 1.0, 5.0] {
                    rd.SetCurrentPosition(&windows::core::GUID::zeroed(), &PROPVARIANT::from((at * 1e7) as i64)).unwrap();
                    let mut l = vec![];
                    for _ in 0..3 {
                        let (mut fl, mut time, mut s) = (0, 0, None);
                        rd.ReadSample(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0, None, Some(&mut fl), Some(&mut time), Some(&mut s)).unwrap();
                        l.push((time as f64 / 1e7, s.map_or(0, |s| s.GetTotalLength().unwrap())));
                    }
                    print!("seek {at}: {l:?} ");
                }
                println!();
            }
        }
    }

    /// Play a clip without sound output. Files: OPENCLIP_TEST_FILES, with `;` between them.
    #[test]
    #[ignore]
    fn play() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            for f in std::env::var("OPENCLIP_TEST_FILES").unwrap().split(';') {
                for ticks in [false, true] {
                    let p = Player::open(Path::new(f), HWND::default(), 0);
                    let t = std::time::Instant::now();
                    while !p.ready() && t.elapsed().as_secs() < 5 {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    let ready = t.elapsed().as_millis();
                    p.play(true);
                    let t = std::time::Instant::now();
                    let mut first = 0;
                    while t.elapsed().as_millis() < 3000 {
                        if ticks {
                            let _ = p.engine().unwrap().tick();
                        }
                        if first == 0 && p.pos() > 0.05 {
                            first = t.elapsed().as_millis();
                        }
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    }
                    println!("{f}: ticks {ticks}, ready {ready} ms, moves after {first} ms, pos {:.2}, state {}, playing {}, error {:?}", p.pos(), p.engine().unwrap().e.GetReadyState(), p.playing(), p.engine().unwrap().e.GetError().map(|e| e.GetErrorCode()));
                }
            }
        }
    }
}
