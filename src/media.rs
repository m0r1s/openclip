//! Clips on the disk: list, thumbnails, playback and trim. All decoding is done by Windows.

use crate::app::{wide, wide_path};
use crate::cut::{Joint, Sound};
use crate::gfx::Img;
use crate::mf::{self, VIDEO};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::SystemTime;
use windows::core::{implement, w, Error, Interface, Result, HRESULT, BSTR, PCWSTR};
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
            if matches!(ext.as_str(), "mp4" | "mkv" | "mov") && owner(&path).is_none() {
                out.push(Clip { path, time: m.modified().unwrap_or(SystemTime::UNIX_EPOCH), bytes: m.len(), len: None, game: None });
            }
        }
    }
    let mut v: Vec<Clip> = vec![];
    // The Windows shell takes only `\\` in paths.
    let folder = &PathBuf::from(folder.display().to_string().replace('/', "\\"));
    add(folder, true, &mut v);
    crate::order::sort(&mut v, |a, b| b.time < a.time);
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
            let mut b: IWICBitmapSource = b.cast()?;
            if w > width {
                (w, h) = (width, (h * width / w).max(1));
                let small = wic.CreateBitmapScaler()?;
                small.Initialize(&b, w, h, WICBitmapInterpolationModeFant)?;
                b = small.cast()?;
            }
            let mut px = vec![0u8; (w * h * 4) as usize];
            b.CopyPixels(std::ptr::null(), w * 4, &mut px)?;
            Ok(Img { w, h, px })
        });
        let _ = DeleteObject(hbm);
        r
    })();
    let img = img.ok().or_else(|| {
        let mut v = None;
        each_frame(path, 1, width, &mut |_, i| { v = Some(i); true }).ok().and(v)
    });
    (img, len)
}

#[cfg(test)]
unsafe fn frames(path: &Path, n: usize, width: u32) -> Result<Vec<Img>> {
    let mut v = vec![];
    each_frame(path, n, width, &mut |_, i| {
        v.push(i);
        true
    })?;
    Ok(v)
}

/// Read the pictures of a file. Windows changes them to the format that the caller wants. Also their size.
unsafe fn picture_reader(path: &Path) -> Result<(IMFSourceReader, u32, u32)> {
    let attr = mf::attributes(1)?;
    attr.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
    let rd = mf::pictures(path, Some(&attr))?;
    let size = rd.GetNativeMediaType(VIDEO, 0)?.GetUINT64(&MF_MT_FRAME_SIZE)?;
    Ok((rd, (size >> 32) as u32, size as u32))
}

/// How long the rows of the decoded picture are.
unsafe fn row(rd: &IMFSourceReader) -> Result<usize> {
    Ok((rd.GetCurrentMediaType(VIDEO)?.GetUINT64(&MF_MT_FRAME_SIZE)? >> 32) as usize)
}

/// Decode `n` pictures at equal distances, `width` pixels wide. For the timeline.
/// `sink` gets each picture at once. When it returns false, the work stops.
pub unsafe fn each_frame(path: &Path, n: usize, width: u32, sink: &mut dyn FnMut(usize, Img) -> bool) -> Result<()> {
    let rd = picture_reader(path)?.0;
    rd.SetCurrentMediaType(VIDEO, None, &mf::media_type(&MFMediaType_Video, &MFVideoFormat_RGB32)?)?;
    let size = rd.GetCurrentMediaType(VIDEO)?.GetUINT64(&MF_MT_FRAME_SIZE)?;
    let (w, h) = ((size >> 32) as u32, size as u32);
    let total = duration(&rd);
    // The mean below needs two points next to each other.
    if w < 2 || h < 2 {
        return Err(no_video());
    }
    let (ow, oh) = (width, (width * h / w).max(1));
    for i in 0..n {
        let at = (total as f64 * (i as f64 + 0.5) / n as f64) as i64;
        mf::seek(&rd, at)?;
        let mut sample = None;
        for _ in 0..8 {
            let r = mf::read(&rd, VIDEO)?;
            let end = r.end();
            sample = r.sample;
            if sample.is_some() || end {
                break;
            }
        }
        let Some(s) = sample else { continue };
        let mut px = vec![255u8; (ow * oh * 4) as usize];
        mf::data(&s, &mut |src| {
            if src.len() < (w * h * 4) as usize {
                return;
            }
            // Mean of 2x2 source points for each output point: good enough for small pictures.
            for (i, p) in px.chunks_exact_mut(4).enumerate() {
                let (x, y) = (i as u32 % ow, i as u32 / ow);
                let (sx, sy) = ((x * w / ow).min(w - 2), (y * h / oh).min(h - 2));
                let (dx, dy) = ((w / ow / 2).clamp(1, w - 1 - sx), (h / oh / 2).clamp(1, h - 1 - sy) * w);
                for (c, p) in p[..3].iter_mut().enumerate() {
                    let sum: u32 = [0, dx, dy, dx + dy].iter().map(|d| src[(sy * w + sx + d) as usize * 4 + c] as u32).sum();
                    *p = (sum / 4) as u8;
                }
            }
        })?;
        if !sink(i, Img { w: ow, h: oh, px }) {
            break;
        }
    }
    Ok(())
}

/// The loudness in `n` equal parts, 0 to 1. Of several sound tracks, the loudest counts in each part.
pub unsafe fn levels(path: &Path, n: usize, go_on: &dyn Fn() -> bool) -> Result<Vec<f32>> {
    let rd = mf::reader(path, None)?;
    let total = duration(&rd).max(1);
    rd.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    let (mut tracks, mut i) = (vec![], 0);
    while let Ok(ty) = rd.GetNativeMediaType(i, 0) {
        if ty.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Audio {
            let ty = mf::media_type(&MFMediaType_Audio, &MFAudioFormat_PCM)?;
            ty.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            if rd.SetCurrentMediaType(i, None, &ty).is_ok() {
                rd.SetStreamSelection(i, true)?;
                tracks.push(i);
            }
        }
        i += 1;
    }
    // For each track: the sum and the count of each part.
    let mut sum = vec![(0f64, 0u32); n * tracks.len()];
    let mut left = tracks.len();
    while left > 0 && go_on() {
        let r = mf::read(&rd, mf::ANY)?;
        left -= r.end() as usize;
        let (Some(s), Some(k)) = (r.sample, tracks.iter().position(|t| *t == r.track)) else { continue };
        mf::data(&s, &mut |b| {
            let pcm = std::slice::from_raw_parts(b.as_ptr() as *const i16, b.len() / 2);
            let cell = &mut sum[k * n + ((r.time.max(0) as f64 / total as f64 * n as f64) as usize).min(n - 1)];
            // Each third value is enough for a line of some pixels.
            cell.0 += pcm.iter().step_by(3).map(|v| (*v as f64 / 32768.0).powi(2)).sum::<f64>();
            cell.1 += pcm.len().div_ceil(3) as u32;
        })?;
    }
    // The root makes quiet parts visible, as the ear hears them.
    let (mut v, mut top) = (vec![0f32; n], 0f32);
    for (i, c) in sum.iter().enumerate() {
        let level = ((c.0 / c.1.max(1) as f64).sqrt() as f32).sqrt();
        v[i % n] = v[i % n].max(level);
        top = top.max(level);
    }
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
    let (rd, w, h) = picture_reader(path)?;
    // The decoder gives NV12 at once. Most of the time would go into the change to colours.
    let mut plain = false;
    for sub in [&MFVideoFormat_NV12, &MFVideoFormat_RGB32] {
        let r = rd.SetCurrentMediaType(VIDEO, None, &mf::media_type(&MFMediaType_Video, sub)?);
        plain = *sub == MFVideoFormat_NV12;
        if r.is_ok() || !plain {
            r?;
            break;
        }
    }
    mf::seek(&rd, (t * 1e7) as i64)?;
    let width = Cell::new(row(&rd)?);
    let mut give = |time: f64, s: &IMFSample| {
        mf::data(s, &mut |px| f(time, if plain { small(px, w as usize, h as usize, width.get(), 1) } else { small(px, w as usize, h as usize, w as usize, 4) }))
    };
    let mut before: Option<(f64, IMFSample)> = None;
    let mut any = false;
    loop {
        let r = mf::read(&rd, VIDEO)?;
        if r.new_type() {
            // Now the decoder knows how long its rows are.
            width.set(row(&rd)?);
        }
        let (time, over, sample) = (r.time as f64 / 1e7, r.end(), r.sample);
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

/// 64 x 36 points of a picture, how bright each one is. `row` = points in a row. `n` = bytes of a point: 4, or 1 for NV12.
fn small(px: &[u8], w: usize, h: usize, row: usize, n: usize) -> Vec<u8> {
    (0..36 * 64).map(|i| {
        let x = px.get(((i / 64 * h / 36) * row + i % 64 * w / 64) * n + n / 4).copied();
        // The green is as good as the brightness. NV12 has it from 16 to 235.
        if n > 1 { x.unwrap_or(0) } else { ((x.unwrap_or(16) as i32 - 16) * 255 / 219).clamp(0, 255) as u8 }
    }).collect()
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
    if out.exists() && !(over && out == path) {
        out = free_name(path, &format!("{base} cut"), "mp4");
    }
    // Not a clip name: the library does not show it.
    clean(path.parent());
    let tmp = path.with_file_name(own_name("openclip-part"));
    let r = make_cut(path, &tmp, parts, how).and_then(|joints| {
        // Never give the user a clip without a picture, and never replace a good clip by it.
        if !same_pictures(path, &tmp, &joints) {
            return Err(no_video());
        }
        // A damaged clip can end early for this program, and the rest of it can still be good for others.
        if over {
            let end = seconds(path)?;
            let want: f64 = parts.iter().map(|p| p.1.min(end) - p.0).sum();
            if seconds(&tmp)? < want - 3.0 {
                crate::log::note("The new clip is too short, so the old one stays");
                return Err(no_video());
            }
        }
        let time = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        // The old clip gets another name first. Only when the new one is in its place, the old one goes away.
        let mut old = PathBuf::new();
        if over {
            let ext = path.extension().unwrap_or_default().to_string_lossy();
            old = free_name(path, &format!("{stem} old"), &ext);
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

/// A file next to `path` that is not there yet: "name.ext", then "name 2.ext".
fn free_name(path: &Path, name: &str, ext: &str) -> PathBuf {
    let mut p = path.with_file_name(format!("{name}.{ext}"));
    for i in 2.. {
        if !p.exists() {
            break;
        }
        p.set_file_name(format!("{name} {i}.{ext}"));
    }
    p
}

/// A name for a file that is only there for a moment. Two processes can work in the same folder.
pub fn own_name(ext: &str) -> String {
    static NR: AtomicU32 = AtomicU32::new(0);
    format!("openclip-{}-{}.{ext}", std::process::id(), NR.fetch_add(1, Ordering::Relaxed))
}

/// The process that made a file with a name from `own_name`.
fn owner(p: &Path) -> Option<u32> {
    let (pid, rest) = p.file_name()?.to_str()?.strip_prefix("openclip-")?.split_once('-')?;
    rest.split_once('.')?.0.parse::<u32>().ok()?;
    pid.parse().ok()
}

/// Remove what a cut left behind when its process ended too early.
fn clean(dir: Option<&Path>) {
    for f in dir.and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten().map(|f| f.path()) {
        if owner(&f).is_some_and(|pid| pid != std::process::id() && !crate::games::runs(pid)) {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// Returns where each part is in the new file.
pub unsafe fn make_cut(path: &Path, out: &Path, parts: &[(f64, f64)], how: &Sound) -> Result<Vec<Joint>> {
    let own = |p: &Path, parts: &[(f64, f64)]| {
        let list = std::cell::OnceCell::new();
        let sound = |q: &Path, x: f64, y: f64| {
            let list: &[u32] = if q == p { list.get_or_init(|| tracks_to_play(p, &|| true).unwrap_or_default()) } else { &[] };
            Ok(complete(q, list, x, y)?)
        };
        let run = |encode: crate::cut::Encode| crate::cut::cut(p, out, parts, how, &|t| first_picture(p).map_or(0.0, |w| w - t), &sound, encode);
        // The places where new and old pictures meet. They must show the same as the old clip.
        let seams = std::cell::RefCell::new(vec![]);
        let t = run(&|x, y, to| {
            seams.borrow_mut().push((x, y));
            Ok(crate::share::again(p, to, x, y)?)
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
    match own(path, parts) {
        // The file from Windows has no names of the tracks. A sound that the user turned off would be there again.
        Err(e) if how.parts != Sound::SAME.parts => return Err(e.into()),
        Err(_) => {}
        Ok(t) => return Ok(t),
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
    let rd = mf::reader(path, None)?;
    mf::only(&rd, i)?;
    rd.SetCurrentMediaType(i, None, &mf::media_type(&MFMediaType_Audio, &MFAudioFormat_Float)?)?;
    let ty = rd.GetCurrentMediaType(i)?;
    let (rate, ch) = (ty.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)? as f64, ty.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?.max(1) as usize);
    mf::seek(&rd, ((a - 0.2).max(0.0) * 1e7) as i64)?;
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
        let r = mf::read(&rd, i)?;
        let time = r.time as f64 / 1e7;
        if r.end() || time > b {
            break;
        }
        let Some(s) = r.sample else { continue };
        let at = (time - a) * rate - run.len() as f64;
        if off.1 > 0 && (at - off.0 / off.1 as f64).abs() > rate / 50.0 {
            let n = run.len() as f64;
            put(&mut run, &mut off);
            off = (at + n, 1);
        } else {
            off = (off.0 + at, off.1 + 1);
        }
        mf::data(&s, &mut |b| {
            let all = std::slice::from_raw_parts(b.as_ptr() as *const f32, b.len() / 4);
            run.extend(all.chunks_exact(ch).map(|f| [f[0], f[1.min(ch - 1)]]));
        })?;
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
    if list.is_empty() {
        return pcm(path, a, b);
    }
    let mut sum = vec![];
    for i in list {
        crate::cut::add(&mut sum, &pcm_of(path, *i, a, b)?, 1.0);
    }
    Ok(sum)
}

/// The time at which Windows shows the first picture. For files with an edit list this is not the time in the file.
unsafe fn first_picture(path: &Path) -> Result<f64> {
    let rd = mf::reader(path, None)?;
    mf::only(&rd, VIDEO)?;
    // The data as it is in the file: nothing is decoded.
    mf::first(&rd, VIDEO)?.map(|t| t as f64 / 1e7).ok_or(no_video())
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
    Ok(duration(&mf::reader(path, None)?) as f64 / 1e7)
}

/// Returns the time of the keyframe at which the new file starts.
unsafe fn trim_to(path: &Path, out: &Path, a: f64, b: f64) -> Result<f64> {
    let dst = wide_path(out);
    let rd = mf::reader(path, None)?;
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
    mf::seek(&rd, (a * 1e7) as i64)?;
    // The picture starts at the keyframe before `a`, but the sound starts at `a`.
    // Find the keyframe and go there again, so both start at the same moment.
    let key = mf::first(&rd, video)?.ok_or(no_video())?;
    mf::seek(&rd, key)?;
    let end = (b * 1e7) as i64;
    // The first video frame after the seek is a keyframe. It is the zero point of the new file.
    let mut zero = None;
    let mut early: Vec<(u32, i64, IMFSample)> = vec![];
    let mut done = vec![false; map.len()];
    while done.iter().any(|d| !d) {
        let r = mf::read(&rd, mf::ANY)?;
        let (idx, time) = (r.track, r.time);
        if r.end() {
            done[idx as usize] = true;
        }
        let Some(s) = r.sample else { continue };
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
    level: [AtomicU32; crate::audio::PARTS],
}

impl Parts {
    /// Make the sound of the player from the parts. `time` is the place in the clip in seconds.
    fn mix(&self, out: &mut [f32], channels: usize, rate: f64, time: f64) {
        // Until the first piece is there, the sound of the file plays on.
        if !self.sound.on() {
            return;
        }
        let level = self.level.each_ref().map(|l| l.load(Ordering::Relaxed) as f32 / 1000.0);
        if level.iter().all(|l| *l == 1.0) {
            // The user can change a level at any moment.
            return self.sound.go(time);
        }
        self.sound.play(out, channels, rate, time, &level);
    }
}

/// All sound streams of the file, and its length in seconds.
unsafe fn sounds(path: &Path) -> Result<(Vec<u32>, f64)> {
    let rd = mf::reader(path, None)?;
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
    if !crate::cut::parts(path).0.is_empty() {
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

    /// `parts`: so many separate sounds. 0 = the complete sound.
    fn start(self: &Arc<Self>, path: &Path, parts: usize) {
        let (me, path) = (self.clone(), path.to_path_buf());
        crate::go(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let mut list = vec![];
            if parts == 0 {
                list = tracks_to_play(&path, &|| !me.now.lock().unwrap().quit).unwrap_or_default();
                me.now.lock().unwrap().on = Some(!list.is_empty());
                me.news.notify_all();
            }
            if parts > 0 || !list.is_empty() {
                me.serve(&|from| {
                    let mut out = vec![];
                    let mut sum = vec![];
                    for i in &list {
                        crate::cut::add(&mut sum, &pcm_of(&path, *i, from, from + 10.0).unwrap_or_default(), 1.0);
                    }
                    if parts == 0 {
                        out.push(Self::short(&sum));
                    }
                    for i in 0..parts {
                        let step = std::env::temp_dir().join(own_name("part"));
                        let v = crate::cut::take_part(&path, &step, i, from, from + 10.0).ok().and_then(|at| pcm(&step, at, at + 10.0).ok());
                        let _ = std::fs::remove_file(&step);
                        out.push(Self::short(&v.unwrap_or_default()));
                    }
                    out
                });
            }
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
        unsafe { mf::media_type(&MFMediaType_Audio, &MFAudioFormat_Float) }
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

/// Windows was asked for the speakers and does not answer. The audio service of Windows can hang for minutes,
/// and then its player waits too and gives no picture.
static DEAF: AtomicBool = AtomicBool::new(false);
/// The number of `NoSound` while Windows takes it in place of the real list of sound devices.
static MUTE: Mutex<Option<u32>> = Mutex::new(None);

/// A list of sound devices that says no at once. With it, the player of Windows plays without sound.
#[implement(IClassFactory)]
struct NoSound;

#[allow(non_snake_case)]
impl IClassFactory_Impl for NoSound_Impl {
    fn CreateInstance(&self, _: Option<&windows::core::IUnknown>, _: *const windows::core::GUID, _: *mut *mut core::ffi::c_void) -> Result<()> {
        Err(E_FAIL.into())
    }
    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

/// The next player of this process gets no sound device, or the real ones again.
unsafe fn mute(on: bool) {
    let mut m = MUTE.lock().unwrap();
    if !on {
        if let Some(n) = m.take() {
            let _ = CoRevokeClassObject(n);
        }
    } else if m.is_none() {
        *m = CoRegisterClassObject(&windows::Win32::Media::Audio::MMDeviceEnumerator, &IClassFactory::from(NoSound), CLSCTX_INPROC_SERVER, REGCLS_MULTIPLEUSE).ok();
    }
}

/// The player of Windows. It works from each thread.
struct Engine {
    e: IMFMediaEngine,
    wic: IWICImagingFactory,
    silent: bool,
}

unsafe impl Send for Engine {}
unsafe impl Sync for Engine {}

type Bitmap = Option<(IWICBitmap, u32, u32)>;

impl Engine {
    unsafe fn new(path: &Path, hwnd: isize, msg: u32, fx: Louder, silent: bool) -> Result<Engine> {
        mute(silent);
        // With such a clip the player never gets ready, and its end waits for ever too.
        if mf::reader(path, None).is_ok_and(|rd| mf::blocks(&rd)) {
            return Err(no_video());
        }
        let f: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
        let attr = mf::attributes(2)?;
        let n: IMFMediaEngineNotify = Notify { hwnd, msg }.into();
        attr.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &n)?;
        attr.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
        let e = f.CreateInstance(0, &attr)?;
        let me = Engine { e, wic: CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?, silent };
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

/// One player on its way, in its own thread: Windows can hang in each step.
#[derive(Default)]
struct Try {
    /// The player, and its first picture.
    done: Mutex<Option<(Result<Engine>, Option<Img>)>>,
    /// Nobody waits for it any more.
    left: AtomicBool,
}

impl Try {
    unsafe fn run(&self, path: &Path, hwnd: isize, msg: u32, fx: Louder, silent: bool) {
        let made = Engine::new(path, hwnd, msg, fx, silent);
        let (mut first, mut since) = (None, None);
        if let Ok(e) = &made {
            // A clip can have sound but no picture. Then it does not wait for ever.
            while !self.left.load(Ordering::Relaxed) && !e.broken() && since.map_or(true, |t: std::time::Instant| t.elapsed().as_millis() < 1000) {
                if e.ready() {
                    since.get_or_insert_with(std::time::Instant::now);
                    if e.tick() && e.copy(&mut None, &mut first).is_ok() {
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
        }
        let mut d = self.done.lock().unwrap();
        if !self.left.load(Ordering::Relaxed) {
            *d = Some((made, first));
        } else if let Ok(e) = made {
            let _ = e.e.Shutdown();
        }
    }
}

impl Start {
    /// Make the player and wait for its first picture. Then the window gets both.
    unsafe fn run(&self, hwnd: isize, msg: u32, begin: impl Fn(Arc<Try>, bool)) {
        let quit = || self.wish.lock().unwrap().quit;
        let mut silent = DEAF.load(Ordering::Relaxed);
        let mut now = Arc::new(Try::default());
        begin(now.clone(), silent);
        let (born, mut asked) = (std::time::Instant::now(), None);
        let late = |t: std::time::Instant| t.elapsed().as_millis() >= 1000;
        let (made, first) = loop {
            if quit() {
                now.left.store(true, Ordering::Relaxed);
            }
            let done = now.done.lock().unwrap().take();
            if let Some(d) = done {
                break d;
            }
            // With `left` the thread ends the player itself. Then it is the only one that still knows `now`.
            if now.left.load(Ordering::Relaxed) && Arc::strong_count(&now) == 1 {
                break (Err(no_video()), None);
            }
            // Is it only slow, or does it wait for a sound device that never comes?
            if !silent && asked.is_none() && late(born) {
                asked = Some(std::time::Instant::now());
                DEAF.store(true, Ordering::Relaxed);
                crate::go(|| {
                    crate::audio::knock();
                    DEAF.store(false, Ordering::Relaxed);
                });
            }
            if !silent && asked.map_or(false, late) && DEAF.load(Ordering::Relaxed) {
                now.left.store(true, Ordering::Relaxed);
                // It can be ready in this moment.
                if now.done.lock().unwrap().is_some() {
                    continue;
                }
                crate::log::note("Windows does not answer when a program wants to play sound. The clip plays without sound");
                silent = true;
                now = Arc::new(Try::default());
                begin(now.clone(), true);
            }
            std::thread::sleep(std::time::Duration::from_millis(4));
        };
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
        let parts = Arc::new(Parts { level: [1000; crate::audio::PARTS].map(AtomicU32::new), ..Default::default() });
        let tracks = Arc::new(Tracks::default());
        tracks.start(path, 0);
        let start = Arc::new(Start::default());
        let (me, file, h) = (start.clone(), path.to_path_buf(), hwnd.0 as isize);
        let (g, p, t) = (gain.clone(), parts.clone(), tracks.clone());
        crate::go(move || unsafe {
            // No CoUninitialize: the player still needs COM after the end of this thread.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            me.run(h, msg, |one, silent| {
                let (file, g, p, t) = (file.clone(), g.clone(), p.clone(), t.clone());
                crate::go(move || {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    one.run(&file, h, msg, Louder { gain: g, parts: p, tracks: t, ty: Default::default(), held: Default::default() }, silent);
                });
            });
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
    /// Windows gives no sound device, so the clip plays without sound.
    pub fn silent(&self) -> bool {
        self.engine().map_or(false, |e| e.silent)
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
    /// Get the `n` separate sounds of the clip ready, so that `levels` works.
    pub unsafe fn load_parts(&self, n: usize) {
        if !self.loading.replace(true) {
            self.parts.sound.go(self.pos());
            self.parts.sound.start(&self.path, n);
        }
    }
    /// The separate sounds. 1.0 = no change.
    pub fn levels(&self, v: [f32; crate::audio::PARTS]) {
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
    out: Rc<RefCell<Option<IShellItem>>>,
    /// Never delete a file for ever: a drive without a recycle bin, or a file that is too large for it.
    safe: bool,
    /// The file stays because of `safe`.
    stay: Rc<Cell<bool>>,
}

#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for Bin_Impl {
    fn PostDeleteItem(&self, _: u32, _: Option<&IShellItem>, hr: HRESULT, new: Option<&IShellItem>) -> Result<()> {
        if hr.is_ok() {
            self.out.replace(new.cloned());
        }
        Ok(())
    }
    fn StartOperations(&self) -> Result<()> { Ok(()) }
    fn FinishOperations(&self, _: HRESULT) -> Result<()> { Ok(()) }
    fn PreRenameItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR) -> Result<()> { Ok(()) }
    fn PostRenameItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR, _: HRESULT, _: Option<&IShellItem>) -> Result<()> { Ok(()) }
    fn PreMoveItem(&self, _: u32, _: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR) -> Result<()> { Ok(()) }
    /// A file that comes back.
    fn PostMoveItem(&self, a: u32, b: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR, hr: HRESULT, new: Option<&IShellItem>) -> Result<()> {
        self.PostDeleteItem(a, b, hr, new)
    }
    fn PreCopyItem(&self, _: u32, _: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR) -> Result<()> { Ok(()) }
    fn PostCopyItem(&self, _: u32, _: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR, _: HRESULT, _: Option<&IShellItem>) -> Result<()> { Ok(()) }
    fn PreDeleteItem(&self, flags: u32, _: Option<&IShellItem>) -> Result<()> {
        // Windows tells here if the file goes to the recycle bin.
        if self.safe && flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
            self.stay.set(true);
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

/// One operation of Windows with one file. Gives the file at its new place, and true when it stays because of `safe`.
unsafe fn file_operation(flags: FILEOPERATION_FLAGS, safe: bool, f: &dyn Fn(&IFileOperation, &IFileOperationProgressSink) -> Result<()>) -> (Option<IShellItem>, bool) {
    let (out, stay) = (Rc::new(RefCell::new(None)), Rc::new(Cell::new(false)));
    let run = || -> Result<()> {
        let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
        op.SetOperationFlags(flags | FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI)?;
        f(&op, &Bin { out: out.clone(), safe, stay: stay.clone() }.into())?;
        op.PerformOperations()
    };
    let _ = run();
    (out.take(), stay.get())
}

/// Free bytes at the place of this folder.
pub fn free_space(folder: &Path) -> Option<u64> {
    let p = folder.ancestors().find(|p| p.is_dir())?;
    let (name, mut free) = (wide_path(p), 0u64);
    unsafe { windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(PCWSTR(name.as_ptr()), Some(&mut free), None, None).ok().map(|_| free) }
}

/// Move files to the recycle bin. Gives those that `restore` can bring back, and those that stay because of `safe`.
/// `safe`: a file that cannot go to the recycle bin stays. Without it, Windows deletes such a file.
pub unsafe fn recycle(paths: &[PathBuf], safe: bool) -> (Vec<Binned>, Vec<PathBuf>) {
    let mut all = (vec![], vec![]);
    // One operation for each file: one that must stay does not stop the others.
    for p in paths {
        let (gone, stay) = file_operation(FOFX_RECYCLEONDELETE, safe, &|op, sink| op.DeleteItem(&shell_item(p)?, sink));
        // Windows can write the same path in another way (`RUNNER~1`), and the caller knows only its own.
        all.0.extend(gone.map(|i| (p.clone(), i)));
        if stay {
            all.1.push(p.clone());
        }
    }
    all
}

/// Bring files back from the recycle bin to their old places. Gives the place of each one now: when another file has
/// the old name, Windows gives a new one. None: it did not come back.
pub unsafe fn restore(files: &[Binned]) -> Vec<Option<PathBuf>> {
    let mut all = vec![];
    for (old, item) in files {
        let bin = place(item);
        let (Some(dir), Some(name)) = (old.parent(), old.file_name()) else {
            all.push(None);
            continue;
        };
        // The folder of a game can be gone when it was empty.
        let _ = std::fs::create_dir_all(dir);
        let wide = wide_path(name.as_ref());
        let new = file_operation(FOF_RENAMEONCOLLISION, false, &|op, sink| op.MoveItem(item, &shell_item(dir)?, PCWSTR(wide.as_ptr()), sink)).0;
        // Windows leaves its note about the old place (`$I...` for the file `$R...`). Without the file it is of no use.
        if let Some(r) = bin.filter(|r| !r.exists()) {
            if let Some(n) = r.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix("$R")) {
                let _ = std::fs::remove_file(r.with_file_name(format!("$I{n}")));
            }
        }
        // The same name is the old place, also when Windows writes the folder in another way.
        all.push(new.and_then(|i| place(&i)).filter(|p| p.exists()).map(|p| if p.file_name() == Some(name) { old.clone() } else { p }));
    }
    all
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

    /// Files that a cut leaves behind when its process ends. Others stay, also when their names are similar.
    #[test]
    fn files_of_a_dead_cut() {
        let dir = std::env::temp_dir().join(format!("openclip-dead-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // No process has an odd number.
        let me = std::process::id();
        let names = ["openclip-7-0.openclip-part", "openclip-7-1.openclip-start.mp4", "openclip-7-2.mp4", "openclip-7.mp4", "openclip-7-x.mp4", "openclip-7-2 cut.mp4", "Game.mp4", &format!("openclip-{me}-3.mp4")];
        names.iter().for_each(|n| std::fs::write(dir.join(n), "x").unwrap());
        let seen = |v: Vec<Clip>| { let mut v: Vec<String> = v.iter().map(|c| c.path.file_name().unwrap().to_string_lossy().into_owned()).collect(); v.sort(); v };
        let clips = ["Game.mp4", "openclip-7-2 cut.mp4", "openclip-7-x.mp4", "openclip-7.mp4"];
        assert_eq!(seen(scan(&dir)), clips);
        clean(Some(&dir));
        assert_eq!(seen(scan(&dir)), clips);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 5);
        std::fs::remove_dir_all(&dir).unwrap();
    }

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

    /// A list of sound devices that fails after this time, as while the audio service of Windows hangs.
    #[implement(IClassFactory)]
    struct Hangs(std::time::Duration);

    #[allow(non_snake_case)]
    impl IClassFactory_Impl for Hangs_Impl {
        fn CreateInstance(&self, _: Option<&windows::core::IUnknown>, _: *const windows::core::GUID, _: *mut *mut core::ffi::c_void) -> Result<()> {
            std::thread::sleep(self.0);
            Err(E_FAIL.into())
        }
        fn LockServer(&self, _: BOOL) -> Result<()> {
            Ok(())
        }
    }

    /// Open OPENCLIP_TEST_FILE, play, jump and close it: with sound, while Windows hangs, and after that.
    /// Run it alone: it changes the sound devices of its process.
    #[test]
    #[ignore]
    fn plays_while_the_sound_hangs() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let file = PathBuf::from(std::env::var("OPENCLIP_TEST_FILE").unwrap());
            let ms = |t: std::time::Instant| t.elapsed().as_millis();
            let show = |what: &str, silent: bool, most: u128| {
                let t = std::time::Instant::now();
                let until = |p: &mut Player, most: u128, done: &dyn Fn(&Player) -> bool| {
                    let t = std::time::Instant::now();
                    while !done(p) && ms(t) < most {
                        p.update();
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    ms(t)
                };
                let mut p = Player::open(&file, HWND::default(), 0);
                let first = until(&mut p, 9000, &|p| p.frame.is_some());
                p.play(true);
                let go = until(&mut p, 5000, &|p| p.pos() > 0.3);
                p.seek(5.0);
                let jump = until(&mut p, 5000, &|p| !p.seeking());
                let (at, quiet, on) = (p.pos(), p.silent(), p.playing());
                let e = std::time::Instant::now();
                p.close();
                let end = ms(e);
                println!("{what}: picture after {first} ms, plays after {go}, jump {jump} to {at:.2}, silent {quiet}, end {end} ms, all {} ms", ms(t));
                assert!(first < most && go < 2000 && jump < 2000 && (at - 5.0).abs() < 0.3 && on && quiet == silent && end < 1000);
                // Closed means that the file can get another name.
                let other = file.with_extension("other");
                std::fs::rename(&file, &other).unwrap();
                std::fs::rename(&other, &file).unwrap();
            };
            show("with sound", false, 2000);
            let hang = IClassFactory::from(Hangs(std::time::Duration::from_secs(12)));
            let n = CoRegisterClassObject(&windows::Win32::Media::Audio::MMDeviceEnumerator, &hang, CLSCTX_INPROC_SERVER, REGCLS_MULTIPLEUSE).unwrap();
            show("Windows hangs", true, 4000);
            show("the next clip", true, 1000);
            CoRevokeClassObject(n).unwrap();
            let t = std::time::Instant::now();
            while DEAF.load(Ordering::Relaxed) && ms(t) < 15000 {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            show("Windows answers again", false, 2000);
        }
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
            assert_eq!(crate::cut::parts(&clip).0, ["Game", "My program", "Microphone"]);
            let mut p = Player::open(&clip, HWND::default(), 0);
            let t = std::time::Instant::now();
            p.load_parts(3);
            while !p.parts.sound.on() || !p.ready() {
                p.update();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            println!("parts ready after {} ms", t.elapsed().as_millis());
            // Almost no change: the sound from the parts must be equal to the mix of the file, also after jumps.
            for (at, level) in [(0.0, [0.998; 5]), (9.3, [0.998; 5]), (4.21, [0.998; 5]), (6.0, [0.5, 0.0, 1.0, 1.0, 1.0])] {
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
                (Sound { gain: 1.5, parts: [0.5, 0.0, 1.0, 1.0, 1.0], only_mix: false, ..Sound::SAME }, [0.14, 0.0, 0.27], &["Game", "Microphone"][..]),
                (Sound { gain: 1.0, parts: [0.0, 1.0, 0.0, 1.0, 1.0], only_mix: false, ..Sound::SAME }, [0.0, 0.18, 0.0], &[]),
                (Sound { gain: 1.0, parts: [1.0, 1.0, 0.25, 1.0, 1.0], only_mix: true, ..Sound::SAME }, [0.18, 0.18, 0.05], &[]),
                (Sound::SAME, [0.18; 3], &["Game", "My program", "Microphone"]),
            ] {
                // One part, and three that are as long together.
                for some_parts in [&[(3.3, 7.7)][..], &[(2.2, 2.7), (4.0, 5.9), (6.0, 8.0)]] {
                    let out = dir.join("changed.mp4");
                    let t = std::time::Instant::now();
                    assert_eq!(make_cut(&clip, &out, some_parts, &how).unwrap().len(), some_parts.len());
                    let ms = t.elapsed().as_millis();
                    assert_eq!(crate::cut::parts(&out).0, left);
                    let mix = some(&pcm(&out, 0.0, 4.4).unwrap());
                    let each: Vec<_> = (0..left.len()).map(|i| {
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

    /// An mkv file (OPENCLIP_TEST_FILE) with a hole in the middle: this program reads only the first half. The user keeps
    /// the old clip, and gets the first half only as a new one.
    #[test]
    #[ignore]
    fn a_damaged_clip_stays() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let dir = std::env::temp_dir().join(format!("openclip hole {}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let clip = dir.join("clip.mkv");
            let mut d = std::fs::read(std::env::var("OPENCLIP_TEST_FILE").unwrap()).unwrap();
            let mid = d.len() / 2;
            d[mid..mid + 60_000].fill(0);
            std::fs::write(&clip, &d).unwrap();
            println!("{:.1} s for Windows", seconds(&clip).unwrap());
            assert!(trim(&clip, &[(1.0, 1e9)], &Sound::SAME, true).is_err());
            assert!(std::fs::read(&clip).unwrap() == d && std::fs::read_dir(&dir).unwrap().count() == 1);
            println!("new clip: {:?}", trim(&clip, &[(1.0, 1e9)], &Sound::SAME, false).map(|p| seconds(&p)));
            // A part before the hole is complete.
            assert!((seconds(&trim(&clip, &[(1.0, 3.0)], &Sound::SAME, true).unwrap()).unwrap() - 2.0).abs() < 0.05);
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

    /// Clips that Windows cannot decode: nothing waits for ever.
    #[test]
    #[ignore]
    fn cannot_decode() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            for f in std::env::var("OPENCLIP_TEST_FILES").unwrap().split(';') {
                let f = Path::new(f);
                let (tell, get) = std::sync::mpsc::channel();
                let file = f.to_path_buf();
                std::thread::spawn(move || {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    let _ = tell.send(format!("thumb {}", thumb(&file, 336).0.is_some()));
                    let mut n = 0;
                    let _ = each_frame(&file, 5, 160, &mut |_, _| { n += 1; true });
                    let _ = tell.send(format!("strip {n}"));
                    let _ = tell.send(format!("levels {}", levels(&file, 50, &|| true).map_or(0, |v| v.len())));
                    let out = std::env::temp_dir().join(own_name("cannot"));
                    let r = make_cut(&file, &out, &[(2.1, 6.5)], &Sound::SAME);
                    let _ = tell.send(format!("cut {}", r.is_ok()));
                    let _ = std::fs::remove_file(&out);
                    let r = crate::share::small(&file, &[(2.1, 6.5)], &Sound::SAME, 10, &|_| {});
                    let _ = tell.send(format!("discord {}", r.is_ok()));
                });
                let mut said = vec![];
                while let Ok(s) = get.recv_timeout(std::time::Duration::from_secs(5)) {
                    said.push(s);
                }
                assert_eq!(said.len(), 5, "{f:?} waits after {said:?}");
                let mut p = Player::open(f, HWND::default(), 0);
                let t = std::time::Instant::now();
                while !p.broken() && p.frame.is_none() && t.elapsed().as_secs() < 5 {
                    p.update();
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                assert!(p.broken() != p.frame.is_some(), "{f:?}");
                println!("{} {said:?} player: broken {} picture {} {} ms", f.file_name().unwrap().to_string_lossy(), p.broken(), p.frame.is_some(), t.elapsed().as_millis());
                let t = std::time::Instant::now();
                p.close();
                println!("  closed after {} ms", t.elapsed().as_millis());
                assert!(t.elapsed().as_millis() < 1000);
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
                            *black += (small(&i.px, i.w as usize, i.h as usize, i.w as usize, 4).iter().all(|v| *v < 8)) as u32;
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
                    let now = small(&i.px, i.w as usize, i.h as usize, i.w as usize, 4);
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
                    rd.SetCurrentPosition(&windows::core::GUID::zeroed(), &windows::core::PROPVARIANT::from((at * 1e7) as i64)).unwrap();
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
