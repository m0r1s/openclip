//! Makes a clip small enough for Discord: a new encode on the graphics card with a fixed size as the target.
//!
//! The picture goes through the decoder, the scaler and the encoder of the graphics card. The sound and the
//! final file come from `cut.rs`, so the index is at the start of the file and Discord can play it at once.

use crate::app::wide;
use crate::cut::{self, Sound};
use crate::media::{loud, make_cut, no_video, own_name, same_pictures, seconds};
use std::path::{Path, PathBuf};
use windows::core::{Interface, Result, PCWSTR, PROPVARIANT};
use windows::Win32::Foundation::{HMODULE, TRUE};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;

/// The limits of Discord in MB: free now, free before, Nitro Basic, Nitro.
pub const LIMITS: [(u32, &str); 4] = [(10, "10 MB"), (20, "20 MB"), (50, "50 MB"), (500, "500 MB")];

/// How the small file looks. Bitrates in bit/s.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Plan {
    w: u32,
    h: u32,
    fps: u32,
    video: u32,
    /// 0 = the sound stays as it is.
    audio: u32,
}

/// The bits per second that a clip with this length can have.
fn bits(len: f64, bytes: f64) -> f64 {
    // The index needs about 1 %, and the encoder does not hit its target exactly. Too large means one more encode.
    bytes * 8.0 * 0.92 / len.max(0.5)
}

/// Is a clip with this length still worth a look inside the limit? 20 MB are enough for 12 minutes.
pub fn fits(len: f64, mb: u32) -> bool {
    bits(len, mb as f64 * 1e6) > 196_000.0
}

/// The best size and frame rate for this many bits. A sharp small picture is better than a large one with blocks.
/// `most` = more bits than that do not help.
fn plan(w: u32, h: u32, fps: f64, len: f64, bytes: f64, most: f64) -> Plan {
    let all = bits(len, bytes);
    let audio = if all < 1_000_000.0 { 96_000 } else { 0 };
    let video = all - if audio > 0 { audio } else { crate::audio::AAC_BITRATE } as f64;
    let video = video.clamp(100_000.0, 60_000_000.0);
    let fps = fps.round().max(1.0) as u32;
    // The H.264 encoders of graphics cards take no side with more than 4096 pixels.
    let long = w.max(h).max(4096);
    let (w, h) = (w * 4096 / long, h * 4096 / long);
    // Bits for each pixel. Below that, games show blocks.
    let fits = |h2: u32, f: u32| video / (w as f64 * h2 as f64 / h as f64 * h2 as f64 * f as f64) >= 0.055;
    let steps = [(h, 60), (1080, 60), (720, 60), (720, 30), (540, 30), (480, 30), (360, 30), (270, 30)];
    let (h2, f) = steps.into_iter().map(|(x, f)| (x.min(h), f.min(fps))).find(|(x, f)| fits(*x, *f)).unwrap_or((270.min(h), 30.min(fps)));
    let even = |x: f64| ((x / 2.0).round() as u32 * 2).max(2);
    Plan { w: even(w as f64 * h2 as f64 / h as f64), h: even(h2 as f64), fps: f, video: video.min(most) as u32, audio }
}

fn pack(a: u32, b: u32) -> u64 {
    (a as u64) << 32 | b as u64
}

unsafe fn attributes() -> Result<IMFAttributes> {
    let mut a = None;
    MFCreateAttributes(&mut a, 8)?;
    Ok(a.unwrap())
}

/// The graphics card for the decoder, the scaler and the encoder.
unsafe fn manager() -> Result<IMFDXGIDeviceManager> {
    let mut device = None;
    D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, Some(&[D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut device), None, None)?;
    let device = device.unwrap();
    let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(TRUE);
    let (mut token, mut m) = (0, None);
    MFCreateDXGIDeviceManager(&mut token, &mut m)?;
    let m = m.unwrap();
    m.ResetDevice(&device, token)?;
    Ok(m)
}

/// Encode the pictures from second `a` to `b` again, for the start of a cut: each one, in the same size and with
/// so many bits that nobody sees a difference.
pub unsafe fn again(src: &Path, out: &Path, a: f64, b: f64) -> Result<()> {
    let (w, h, fps) = look(src)?;
    let bytes = std::fs::metadata(src)?.len() as f64;
    let bits = (bytes * 16.0 / seconds(src)?.max(1.0)).max(w as f64 * h as f64 * fps * 0.2).clamp(4e6, 120e6);
    let p = Plan { w, h, fps: fps.round().max(1.0) as u32, video: bits as u32, audio: 0 };
    if let Ok(g) = manager() {
        if video(src, out, a, b, &p, Some(&g), true, &|_| {}).is_ok() {
            return Ok(());
        }
    }
    video(src, out, a, b, &p, None, true, &|_| {})
}

/// Encode the picture from `a` to `b` seconds. `step` gets the part that is done.
/// `each`: each picture one time, whatever its length is.
unsafe fn video(src: &Path, out: &Path, a: f64, b: f64, p: &Plan, gpu: Option<&IMFDXGIDeviceManager>, each: bool, step: &dyn Fn(f32)) -> Result<()> {
    let at = attributes()?;
    // The simple one cannot change the size.
    at.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
    let to = attributes()?;
    to.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
    if let Some(m) = gpu {
        at.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, m)?;
        at.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        to.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, m)?;
        to.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
    }
    let (file, name) = (wide(&src.display().to_string()), wide(&out.display().to_string()));
    let rd = MFCreateSourceReaderFromURL(PCWSTR(file.as_ptr()), &at)?;
    let v = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    rd.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    rd.SetStreamSelection(v, true)?;
    // Players guess the colours of small pictures wrongly when the file does not tell them.
    let sdr = vec![
        (MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32),
        (MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32),
        (MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32),
        (MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32),
    ];
    // Pictures next to old ones keep what the clip says, or does not say.
    let colours = if each { colours(src)? } else { sdr };
    let kind = |sub: &windows::core::GUID| -> Result<IMFMediaType> {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, sub)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(p.w, p.h))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        for (key, x) in &colours {
            t.SetUINT32(key, *x)?;
        }
        Ok(t)
    };
    rd.SetCurrentMediaType(v, None, &kind(&MFVideoFormat_NV12)?)?;
    // The scaler gets the colours of the clip with the first picture.
    rd.ReadSample(v, 0, None, Some(&mut 0), Some(&mut 0), Some(&mut None))?;
    let x = rd.cast::<IMFSourceReaderEx>()?;
    for i in 0.. {
        let (mut t, mut what) = (None, windows::core::GUID::zeroed());
        if x.GetTransformForStream(v, i, Some(&mut what), &mut t).is_err() {
            break;
        }
        let Some(t) = t.filter(|_| what == MFT_CATEGORY_VIDEO_PROCESSOR) else { continue };
        // The scaler makes a constant frame rate: it leaves pictures out when the file tells a wrong one.
        if let Ok(a) = t.GetAttributes() {
            let _ = a.SetUINT32(&MF_XVP_DISABLE_FRC, 1);
        }
        let old = t.GetInputCurrentType(0)?;
        if each {
            // The same colours before and after it, also when they are not known. Else it changes the picture, and
            // these pictures stand next to old ones.
            let new = MFCreateMediaType()?;
            old.CopyAllItems(&new)?;
            for key in [MF_MT_YUV_MATRIX, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_TRANSFER_FUNCTION] {
                match colours.iter().find(|c| c.0 == key) {
                    Some(c) => new.SetUINT32(&key, c.1)?,
                    None => {
                        let _ = new.DeleteItem(&key);
                    }
                }
            }
            t.SetInputType(0, &new, 0)?;
        } else if old.GetUINT32(&MF_MT_TRANSFER_FUNCTION).is_err() {
            // The clip does not tell its brightness curve, like those of OpenClip. Windows would guess it wrong in
            // some sizes, and the picture becomes much brighter.
            let new = MFCreateMediaType()?;
            old.CopyAllItems(&new)?;
            new.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            new.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            t.SetInputType(0, &new, 0)?;
        }
    }

    let wr = MFCreateSinkWriterFromURL(PCWSTR(name.as_ptr()), None, &to)?;
    let t = kind(&MFVideoFormat_H264)?;
    t.SetUINT64(&MF_MT_FRAME_RATE, pack(p.fps, 1))?;
    t.SetUINT32(&MF_MT_AVG_BITRATE, p.video)?;
    t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
    let i = wr.AddStream(&t)?;
    let how = attributes()?;
    how.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32)?;
    how.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, p.video)?;
    how.SetUINT32(&CODECAPI_AVEncCommonMaxBitRate, p.video.saturating_mul(2))?;
    how.SetUINT32(&CODECAPI_AVEncMPVGOPSize, p.fps * 4)?;
    how.SetUINT32(&CODECAPI_AVEncMPVDefaultBPictureCount, if each { 0 } else { 2 })?;
    how.SetUINT32(&CODECAPI_AVEncCommonQualityVsSpeed, 100)?;
    let inp = kind(&MFVideoFormat_NV12)?;
    inp.SetUINT64(&MF_MT_FRAME_RATE, pack(p.fps, 1))?;
    // Some encoders do not know all of these wishes.
    wr.SetInputMediaType(i, &inp, &how).or_else(|_| wr.SetInputMediaType(i, &inp, None))?;
    wr.BeginWriting()?;

    rd.SetCurrentPosition(&windows::core::GUID::zeroed(), &PROPVARIANT::from((a * 1e7) as i64))?;
    let one = 10_000_000 / p.fps as i64;
    let mut last = -1i64;
    // Windows writes the pictures one after the other and forgets gaps. So the picture before fills them.
    let mut before: Option<IMFSample> = None;
    let fill = |before: &Option<IMFSample>, from: i64, to: i64| -> Result<()> {
        let Some(s) = before else { return Ok(()) };
        for n in from..to {
            let copy = MFCreateSample()?;
            copy.AddBuffer(&s.GetBufferByIndex(0)?)?;
            copy.SetSampleTime(n * one)?;
            copy.SetSampleDuration(one)?;
            wr.WriteSample(i, &copy)?;
        }
        Ok(())
    };
    loop {
        let (mut flags, mut time, mut sample) = (0, 0, None);
        rd.ReadSample(v, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))?;
        let t = time as f64 / 1e7;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 || t >= b - 0.001 {
            break;
        }
        let Some(s) = sample else { continue };
        // The place in the new frame rate. More pictures than places: the others are left out.
        let n = if each { last + 1 } else { ((t - a) * p.fps as f64 + 0.01).floor() as i64 };
        if t < a - 0.002 || n <= last {
            continue;
        }
        let first = (last < 0).then(|| s.clone());
        // The picture can start later than the sound. Then the first one fills the start.
        fill(if last < 0 { &first } else { &before }, last + 1, n)?;
        last = n;
        s.SetSampleTime(n * one)?;
        s.SetSampleDuration(one)?;
        wr.WriteSample(i, &s)?;
        before = Some(s);
        step(((t - a) / (b - a)) as f32);
    }
    if last < 0 {
        return Err(no_video());
    }
    if each {
        return wr.Finalize();
    }
    fill(&before, last + 1, ((b - a) * p.fps as f64).round() as i64)?;
    wr.Finalize()
}

/// What a clip tells about its colours. Only the decoder knows it, after the first picture.
unsafe fn colours(path: &Path) -> Result<Vec<(windows::core::GUID, u32)>> {
    let t = wide(&path.display().to_string());
    let rd = MFCreateSourceReaderFromURL(PCWSTR(t.as_ptr()), None)?;
    let v = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    rd.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    rd.SetStreamSelection(v, true)?;
    // A decoder without NV12 (10 bit) tells it in the type of the file, or not at all.
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
    if rd.SetCurrentMediaType(v, None, &t).is_ok() {
        let (mut flags, mut sample) = (0, None);
        while sample.is_none() && flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 == 0 {
            rd.ReadSample(v, 0, None, Some(&mut flags), None, Some(&mut sample))?;
        }
    }
    let t = rd.GetCurrentMediaType(v)?;
    let all = [MF_MT_YUV_MATRIX, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_TRANSFER_FUNCTION];
    // 0 and 1 of the primaries mean "unknown".
    Ok(all.iter().filter_map(|k| t.GetUINT32(k).ok().map(|x| (*k, x))).filter(|c| c.0 != MF_MT_VIDEO_PRIMARIES || c.1 > 1).collect())
}

/// Size, frame rate and length of a clip.
unsafe fn look(path: &Path) -> Result<(u32, u32, f64)> {
    let t = wide(&path.display().to_string());
    let rd = MFCreateSourceReaderFromURL(PCWSTR(t.as_ptr()), None)?;
    let ty = rd.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)?;
    let size = ty.GetUINT64(&MF_MT_FRAME_SIZE)?;
    let fps = ty.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(pack(60, 1));
    Ok(((size >> 32) as u32, size as u32, (fps >> 32) as f64 / (fps as u32).max(1) as f64))
}

/// Make a file for Discord with the part from `a` to `b` seconds. It is never larger than `mb`.
/// The file is in a new folder in the temporary folder and stays until the next one.
/// True: Windows cannot decode the sound of the clip, so the copy has none.
pub unsafe fn small(src: &Path, parts: &[(f64, f64)], how: &Sound, mb: u32, step: &dyn Fn(f32)) -> Result<(PathBuf, bool)> {
    // MB can mean 1 000 000 or 1 048 576 bytes. The smaller one is always right.
    let limit = mb as u64 * 1_000_000;
    let all = std::env::temp_dir().join("OpenClip");
    std::fs::create_dir_all(&all)?;
    for f in std::fs::read_dir(&all)?.flatten() {
        // Only the folders from here, and not those of another OpenClip that runs. Something else can have the same place.
        let name = f.file_name();
        let owner = name.to_str().and_then(|n| n.strip_prefix("copy-openclip-")?.strip_suffix(".dir")?.split_once('-')).filter(|x| x.1.parse::<u32>().is_ok());
        let Some(pid) = owner.and_then(|x| x.0.parse::<u32>().ok()) else { continue };
        // A link can lead to files that are not from here.
        const LINK: u32 = 0x400;
        let real = f.path().symlink_metadata().map_or(false, |m| m.is_dir() && std::os::windows::fs::MetadataExt::file_attributes(&m) & LINK == 0);
        if !real {
            continue;
        }
        if pid == std::process::id() || !crate::games::runs(pid) {
            for x in std::fs::read_dir(f.path()).into_iter().flatten().flatten().filter(|x| x.path().extension().map_or(false, |e| e == "mp4" || e == "part")) {
                let _ = std::fs::remove_file(x.path());
            }
            // Works only for an empty folder.
            let _ = std::fs::remove_dir(f.path());
        }
    }
    // A program that still reads the old copy keeps its file. So each copy has its own folder.
    let dir = all.join(format!("copy-{}", own_name("dir")));
    std::fs::create_dir_all(&dir)?;
    let r = match parts {
        [(a, b)] => small_in(&dir, src, src, *a, *b, how, limit, step),
        _ => {
            // First one clip from the parts, then that one becomes small.
            let all = dir.join("all.part");
            let r = make_cut(src, &all, parts, &Sound { only_mix: true, ..*how }).and_then(|_| small_in(&dir, src, &all, 0.0, 1e9, &Sound::SAME, limit, step));
            let _ = std::fs::remove_file(&all);
            r
        }
    };
    if r.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    r
}

/// `clip` gives the name.
unsafe fn small_in(dir: &Path, clip: &Path, src: &Path, a: f64, b: f64, how: &Sound, limit: u64, step: &dyn Fn(f32)) -> Result<(PathBuf, bool)> {
    // The name can have dots in it.
    let mut name = clip.file_stem().unwrap_or_default().to_os_string();
    name.push(".mp4");
    let out = dir.join(name);
    let len = seconds(src)?;
    let (a, b) = (a.max(0.0), b.min(len));
    let how = Sound { only_mix: true, ..*how };

    // Small enough already? Then no new encode. Discord shows only H.264 everywhere.
    let bytes = std::fs::metadata(src)?.len() as f64 * (b - a) / len.max(0.01);
    if bytes < limit as f64 * 1.1 {
        if let Ok(t) = make_cut(src, &out, &[(a, b)], &how) {
            if std::fs::metadata(&out)?.len() <= limit && cut::is_h264(&out) && !cut::hides(&out, false) && same_pictures(src, &out, &t) {
                step(1.0);
                return Ok((out, false));
            }
        }
    }

    let (w, h, fps) = look(src)?;
    // The clip can be AV1 or HEVC. H.264 needs up to 2.5 times more for the same picture.
    let most = (std::fs::metadata(src)?.len() as f64 * 8.0 / len.max(0.01) * 2.5).max(2_000_000.0);
    let mut p = plan(w, h, fps, b - a, limit as f64, most);
    let (pic, sound) = (dir.join("picture.part"), dir.join("sound.part"));
    let mut lost = false;
    let r = (|| {
        let voice = match make_cut(src, &sound, &[(a, b)], &Sound { no_video: true, bitrate: p.audio, ..how }) {
            Ok(_) => true,
            // Nobody hears that the sound is missing until it is too late.
            Err(e) => match loud(src, a, b) {
                Ok(true) => return Err(e),
                Ok(false) => false,
                // The player is silent too, but the user must know it.
                Err(_) => {
                    lost = true;
                    false
                }
            },
        };
        let mut gpu = manager().ok();
        #[cfg(test)]
        if std::env::var("OPENCLIP_TEST_CPU").is_ok() {
            gpu = None;
        }
        for _ in 0..4 {
            if let Err(e) = video(src, &pic, a, b, &p, gpu.as_ref(), false, step) {
                #[cfg(test)]
                println!("no graphics card: {e}");
                // Without the graphics card it is slow, but it works.
                if gpu.take().is_none() {
                    return Err(e);
                }
                video(src, &pic, a, b, &p, None, false, step)?;
            }
            cut::join(&pic, voice.then_some(sound.as_path()), &out)?;
            let size = std::fs::metadata(&out)?.len();
            #[cfg(test)]
            println!("   {p:?}: {size} bytes");
            if size <= limit {
                return Ok(());
            }
            p.video = (p.video as f64 * limit as f64 / size as f64 * 0.94) as u32;
        }
        Err(no_video())
    })();
    let _ = std::fs::remove_file(&pic);
    let _ = std::fs::remove_file(&sound);
    r.map(|_| (out, lost))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans() {
        let p = |len, mb: f64| plan(1920, 1080, 60.0, len, mb * 1e6, 1e9);
        for (len, mb) in [(15.0, 20.0), (30.0, 20.0), (60.0, 20.0), (120.0, 20.0), (300.0, 20.0), (600.0, 20.0), (30.0, 500.0)] {
            println!("{len} s in {mb} MB: {:?}", p(len, mb));
        }
        assert_eq!((p(15.0, 20.0).h, p(15.0, 20.0).fps), (1080, 60));
        assert_eq!((p(30.0, 20.0).h, p(30.0, 20.0).fps), (720, 60));
        assert_eq!((p(60.0, 20.0).h, p(60.0, 20.0).fps), (720, 30));
        let q = plan(7680, 2160, 60.0, 5.0, 5e8, 1e9);
        assert_eq!((q.w, q.h), (4096, 1152));
        // Never larger than the clip itself, and always even.
        let q = plan(853, 480, 30.0, 5.0, 2e7, 1e9);
        assert_eq!((q.w, q.h, q.fps), (854, 480, 30));
        assert!(fits(600.0, 20) && fits(300.0, 10) && !fits(900.0, 10));
    }

    /// Each file in OPENCLIP_TEST_FILES, with the limit OPENCLIP_TEST_MB. The results go to OPENCLIP_TEST_OUT.
    #[test]
    #[ignore]
    fn small_files() {
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let mb: u32 = std::env::var("OPENCLIP_TEST_MB").map_or(20, |v| v.parse().unwrap());
            let to = PathBuf::from(std::env::var("OPENCLIP_TEST_OUT").unwrap());
            for (n, f) in std::env::var("OPENCLIP_TEST_FILES").unwrap().split(';').enumerate() {
                let src = Path::new(f);
                let len = seconds(src).unwrap();
                for (k, parts) in [vec![(0.0, 1e9)], vec![(len * 0.31, len * 0.62)], vec![(len * 0.1, len * 0.3), (len * 0.5, len * 0.8)]].into_iter().enumerate() {
                    let (a, b) = parts[0];
                    let t = std::time::Instant::now();
                    let steps = std::cell::Cell::new(0);
                    let r = small(src, &parts, &Sound::SAME, mb, &|_| steps.set(steps.get() + 1));
                    let ms = t.elapsed().as_millis();
                    let (out, lost) = r.unwrap();
                    println!("   loud {:?}, lost {lost}", loud(src, a, b.min(len)).map_err(|e| e.message()));
                    let size = std::fs::metadata(&out).unwrap().len();
                    let want: f64 = parts.iter().map(|p| p.1.min(len) - p.0).sum();
                    let got = seconds(&out).unwrap();
                    // The same picture at three places?
                    let same: Vec<bool> = [0.2, 0.55, 0.8].iter().map(|x| {
                        // Where this second is in the old clip.
                        let (mut t, mut i) = (want * x, 0);
                        while t > parts[i].1.min(len) - parts[i].0 {
                            t -= parts[i].1 - parts[i].0;
                            i += 1;
                        }
                        crate::media::same_picture(src, &out, parts[i].0, want * x - t, t)
                    }).collect();
                    println!("{} {a:.1} s: {:.1} -> {:.2} MB in {ms} ms, {got:.2} of {want:.2} s, {} steps, picture {same:?}", src.file_name().unwrap().to_string_lossy(), std::fs::metadata(src).unwrap().len() as f64 / 1e6, size as f64 / 1e6, steps.get());
                    assert!(size <= mb as u64 * 1_000_000 && (got - want).abs() < 0.1);
                    assert_eq!(out.file_stem(), src.file_stem());
                    std::fs::rename(&out, to.join(format!("small {n} {k}.mp4"))).unwrap();
                }
            }
        }
    }
}
