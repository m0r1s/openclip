//! The recorder thread: capture, encode, keep the last N seconds, save on request.

use crate::audio::qpc;
use crate::encoder::RateControl;
use crate::{audio, capture, codec, encoder, film, h264, mp4, ring};
use crate::num::F;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;
use windows::core::Result;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, SYSTEMTIME, WPARAM};
use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_LITE, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, GetCurrentProcess, SetProcessWorkingSetSize, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE,
    TIMER_ALL_ACCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// Posted to the tray window after a save. The result is in `RESULTS`.
pub const WM_APP_SAVED: u32 = WM_APP + 2;

pub const STATE_STARTING: u32 = 0;
pub const STATE_RECORDING: u32 = 1;
pub const STATE_ERROR: u32 = 2;

#[derive(Clone)]
pub struct Config {
    pub fps: u32,
    /// The length of the buffer: the longest clip.
    pub clip_seconds: u32,
    pub rc: RateControl,
    /// The name of the video encoder. Empty = automatic.
    pub encoder: String,
    /// The video format of the clips, as in the settings.
    pub format: u32,
    /// Output height in pixels. 0 = the height of the screen.
    pub height: u32,
    /// A full screen in 4:3 fills the clip, as it fills the screen. Else it gets black bars.
    pub stretch: bool,
    pub folder: PathBuf,
    pub sound: audio::Wish,
    /// Keep the replay in a temporary file, not in RAM.
    pub disk: bool,
    /// Record only the game, not the other windows. See only.rs.
    pub only_game: bool,
    /// Test mode: stop the program at the first error.
    pub test: bool,
    /// Measurement only. 1 = capture without encoder, 2 = no capture and no encoder, 3 = the graphics card without the
    /// screen, 4 = with the screen, but without calls.
    pub probe: u32,
    /// Give unused RAM pages back to Windows after the start.
    pub trim: bool,
    /// Measurement only: encode all frames, also when the screen did not change.
    pub no_fill: bool,
    /// Measurement only: copy each desktop image before the conversion.
    pub no_direct: bool,
    /// Measurement only: convert with the video processor of the driver, not with the shader.
    pub no_shader: bool,
}

/// How a new clip gets its name and folder.
#[derive(Clone, Default)]
pub struct Naming {
    pub pattern: String,
    /// See `settings::DATES`.
    pub date: u32,
    /// One folder for each game.
    pub folders: bool,
}

/// Numbers for the page with the technical values. The recorder writes them twice per second.
#[derive(Clone, Default)]
pub struct Stats {
    pub screen: String,
    pub source: (u32, u32, f64),
    pub video: (u32, u32, u32),
    pub encoder: String,
    pub conversion: String,
    pub limit: u32,
    pub ms: u64,
    /// Frame numbers up to now, frames that came too late, new screen images, frames for the encoder, bytes.
    pub frames: u64,
    pub late: u64,
    pub images: u64,
    pub encoded: u64,
    pub bytes: u64,
    pub ring: usize,
    pub ram: usize,
    pub disk: bool,
    pub lost: u32,
    pub sound: usize,
    pub tracks: usize,
    pub devices: [String; 2],
    pub opens: u32,
    pub jumps: u32,
    /// See `AudioShared::missing`.
    pub missing: u32,
    pub opening: bool,
    /// The last save: time in ms, and bytes.
    pub saved: (u32, u64),
}

#[derive(Default)]
pub struct Shared {
    /// Save a clip of this number of seconds. 0 = nothing to do.
    pub save: AtomicU32,
    pub quit: AtomicBool,
    pub saves_done: AtomicU32,
    /// Goes up with each pass of the recorder. When it stays the same, the recorder hangs.
    pub beat: AtomicU32,
    /// How often the recorder stopped with an error.
    pub fails: AtomicU32,
    pub state: AtomicU32,
    /// How much of the clip length is in the buffer, in ms, and about how large a clip is now, in KB.
    pub filled: AtomicU32,
    pub size: AtomicU32,
    /// Window that gets WM_APP_SAVED. 0 = none.
    pub notify: AtomicIsize,
    /// The game that is in front, and the pattern for the clip name. The tray program keeps them up to date.
    pub game: std::sync::Mutex<Option<String>>,
    pub name: std::sync::Mutex<Naming>,
    /// The screen to record: its name, and a number that goes up with each change.
    pub screen: std::sync::Mutex<String>,
    pub screen_nr: AtomicU32,
    /// The window of the game, 0 = no game runs. For `Config::only_game`, and for the track with the sound of the game.
    pub window: AtomicIsize,
    /// For how many ms the game is not visible. `u32::MAX`: the buffer has no picture of a game.
    pub unseen: AtomicU32,
    pub stats: std::sync::Mutex<Stats>,
    /// Loudness of the microphone in percent.
    pub mic_volume: Arc<AtomicU32>,
    /// The user wants a recording from start to stop. See film.rs.
    pub film: AtomicBool,
    /// How long the recording is, in ms and one more. 0 = there is none.
    pub film_ms: AtomicU32,
    /// The game that is in front now, for the name of the recording.
    pub film_game: std::sync::Mutex<Option<String>>,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Shared {
            name: std::sync::Mutex::new(Naming { pattern: crate::settings::NAME.into(), ..Default::default() }),
            unseen: AtomicU32::new(u32::MAX),
            mic_volume: Arc::new(AtomicU32::new(100)),
            ..Default::default()
        })
    }
}

/// The path of a new clip. It never replaces a file.
pub fn clip_path(folder: &Path, name: &Naming, game: Option<&str>, time: SYSTEMTIME) -> PathBuf {
    let n = crate::settings::clip_name(&name.pattern, game, time, name.date);
    let of = crate::settings::file_name(game.unwrap_or(crate::games::DESKTOP));
    let folder = if name.folders && !of.is_empty() { folder.join(of) } else { folder.to_path_buf() };
    let mut p = folder.join(format!("{n}.mp4"));
    let mut i = 2;
    while p.exists() {
        p = folder.join(format!("{n} {i}.mp4"));
        i += 1;
    }
    p
}

/// Get the sound for video frames `first..=last` from the audio buffer.
/// The first track is the mix. The parts follow when at least two of them have sound.
fn clip_audio(sh: &audio::AudioShared, first: u64, last: u64, fps: u32) -> Vec<mp4::AudioInfo> {
    use audio::{AAC_DELAY, FRAME, RATE};
    // Position of the clip start and end in the decoded sound.
    let d0 = first as i64 * RATE / fps as i64 + AAC_DELAY;
    let d1 = (last as i64 + 1) * RATE / fps as i64 + AAC_DELAY;
    // The first complete frame. The up to 21 ms before it are silent: Windows plays all the sound late
    // when an edit list starts inside of the sound.
    let k_start = (d0 + FRAME - 1).div_euclid(FRAME).max(0) as u64;
    let k_end = ((d1 + FRAME - 1) / FRAME) as u64;
    sh.wait_until(k_end);
    let mut v: Vec<mp4::AudioInfo> = sh.rings.lock().unwrap().iter().map(|ring| {
        let (got, frames) = ring.range(k_start, k_end);
        let lead_ms = (((got as i64 * FRAME - d0).max(0) * 1000 + RATE / 2) / RATE) as u32;
        mp4::AudioInfo { frames, lead_ms, bitrate: audio::AAC_BITRATE, name: "OpenClip".into() }
    }).collect();
    let mix = v.remove(0);
    if mix.frames.is_empty() {
        return vec![];
    }
    let loud: Vec<bool> = v.iter().map(|t| t.frames.iter().any(|f| f[..] != audio::SILENT_FRAME)).collect();
    if v.len() == sh.names.len() {
        v.iter_mut().zip(audio::labels(&sh.names, &loud)).for_each(|(t, n)| t.name = n);
    }
    let mut on = loud.iter();
    v.retain(|_| *on.next().unwrap());
    if v.len() < 2 {
        v.clear();
    }
    v.insert(0, mix);
    v
}

#[link(name = "kernel32")]
extern "system" {
    pub fn QueryThreadCycleTime(thread: HANDLE, cycles: *mut u64) -> i32;
}

/// False on the lock screen and while Windows asks for the administrator.
fn desktop_is_open() -> bool {
    use windows::Win32::System::StationsAndDesktops::*;
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
            Ok(d) => {
                let mut b = [0u16; 32];
                let ok = GetUserObjectInformationW(HANDLE(d.0), UOI_NAME, Some(b.as_mut_ptr() as *mut _), 64, None).is_ok();
                let _ = CloseDesktop(d);
                ok && String::from_utf16_lossy(&b).trim_end_matches('\0') == "Default"
            }
            Err(_) => false,
        }
    }
}

/// What the tray program must do about a recorder that has a problem.
#[derive(PartialEq, Debug)]
pub enum Alarm {
    /// It does not record. It tries again by itself.
    Stopped,
    /// It does not answer any more. It needs a new thread.
    Hangs,
    /// It records again after a stop.
    Again,
}

/// Looks at the recorder every two seconds.
#[derive(Default)]
pub struct Guard {
    told: bool,
    fails: u32,
    beat: u32,
    still: u32,
}

impl Guard {
    /// Looks without a beat until the recorder counts as hung: 8 seconds.
    const HANGS: u32 = 4;

    pub fn look(&mut self, state: u32, fails: u32, beat: u32) -> Option<Alarm> {
        self.still = if beat == self.beat { self.still + 1 } else { 0 };
        self.beat = beat;
        if self.still >= Self::HANGS {
            // The new recorder counts from zero. The user hears about it when it records.
            *self = Guard { told: true, ..Default::default() };
            return Some(Alarm::Hangs);
        }
        let failed = fails != self.fails;
        self.fails = fails;
        if state == STATE_RECORDING && (self.told || failed) {
            self.told = false;
            return Some(Alarm::Again);
        }
        if state != STATE_RECORDING && failed && !self.told {
            self.told = true;
            return Some(Alarm::Stopped);
        }
        None
    }
}

/// Record until `shared.quit` is set. After an error (GPU reset, no desktop), try again.
pub fn run(cfg: Config, shared: Arc<Shared>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    run_loop(cfg, shared);
    unsafe {
        CoUninitialize();
    }
}

fn run_loop(cfg: Config, shared: Arc<Shared>) {
    while !shared.quit.load(Ordering::Relaxed) {
        // Media Foundation starts one time for the life of the program.
        static MF: std::sync::Once = std::sync::Once::new();
        MF.call_once(|| unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        });
        crate::stamp("Media Foundation started");
        let r = record(&cfg, &shared);
        shared.film_ms.store(0, Ordering::Relaxed);
        shared.state.store(STATE_ERROR, Ordering::Relaxed);
        match r {
            Ok(true) => break,
            // Another graphics card has the screen now. Start again with that card.
            Ok(false) => {
                shared.state.store(STATE_STARTING, Ordering::Relaxed);
                continue;
            }
            Err(e) => {
                eprintln!("recorder stopped: {e}");
                crate::log::fault(format!("The recorder stopped, last step \"{}\": {e}", crate::log::last_step().trim()));
            }
        }
        shared.fails.fetch_add(1, Ordering::Relaxed);
        // The replay is gone, so a clip that the user asked for in the last moment is not possible.
        if shared.save.swap(0, Ordering::Relaxed) > 0 {
            saved(&shared, None);
        }
        if cfg.test {
            std::process::exit(1);
        }
        for _ in 0..20 {
            if shared.quit.load(Ordering::Relaxed) {
                return;
            }
            shared.beat.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

/// Stops the sound at the end of `record`, also after an error.
struct Quiet(Option<Arc<audio::AudioShared>>);

impl Drop for Quiet {
    fn drop(&mut self) {
        if let Some(sh) = &self.0 {
            sh.quit.store(true, Ordering::Relaxed);
            sh.wake();
        }
    }
}

/// The clips that are not on the disk yet. The program must not end before them.
static OPEN: (std::sync::Mutex<u32>, std::sync::Condvar) = (std::sync::Mutex::new(0), std::sync::Condvar::new());

struct Open;

impl Open {
    fn new() -> Open {
        *OPEN.0.lock().unwrap() += 1;
        Open
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        *OPEN.0.lock().unwrap() -= 1;
        OPEN.1.notify_all();
    }
}

/// Wait until all clips are on the disk, but not longer than `most`.
pub fn wait_for_saves(most: std::time::Duration) {
    drop(OPEN.1.wait_timeout_while(OPEN.0.lock().unwrap(), most, |n| *n > 0));
}

/// The results of the saves, in order: the new clip, or None after an error. One for each WM_APP_SAVED.
pub static RESULTS: std::sync::Mutex<std::collections::VecDeque<Option<PathBuf>>> = std::sync::Mutex::new(std::collections::VecDeque::new());

/// Tell the tray program how a save ended.
pub fn saved(shared: &Shared, clip: Option<PathBuf>) {
    RESULTS.lock().unwrap().push_back(clip);
    shared.saves_done.fetch_add(1, Ordering::Relaxed);
    let hwnd = shared.notify.load(Ordering::Relaxed);
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut _), WM_APP_SAVED, WPARAM(0), LPARAM(0));
        }
    }
}

/// Did the user ask for a clip? Then save it. `n` = the number of the next frame, `from` = the first one with a picture.
fn save_clip(cfg: &Config, shared: &Arc<Shared>, ring: &ring::Ring, from: u64, n: u64, size: (u32, u32), fill: Option<&h264::StreamInfo>, sound: Option<&Arc<audio::AudioShared>>) {
    let want = shared.save.swap(0, Ordering::Relaxed).min(cfg.clip_seconds);
    if want == 0 {
        return;
    }
    let ((w, h), fps) = (size, cfg.fps);
    // The writer thread shares the frame data. The recorder does not wait for the disk.
    let clip_start = n.saturating_sub(want as u64 * fps as u64).max(from);
    let frames = ring.snapshot(clip_start);
    let fill2 = fill.cloned();
    let clip_end = n;
    let (sps, pps, vps) = (ring.sps.clone(), ring.pps.clone(), ring.vps.clone());
    let game = shared.game.lock().unwrap().clone();
    let (folder, name, time) = (cfg.folder.clone(), shared.name.lock().unwrap().clone(), unsafe { GetLocalTime() });
    let open = Open::new();
    let shared2 = shared.clone();
    let ash = sound.cloned();
    crate::go(move || {
        let t = Instant::now();
        let path = clip_path(&folder, &name, game.as_deref(), time);
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let frames = h264::fill(frames, clip_start, clip_end, fill2.as_ref());
        let pps2 = fill2.as_ref().map(|f| &f.pps[..]).or((!vps.is_empty()).then_some(&vps));
        let info = mp4::VideoInfo { width: w, height: h, fps, sps: &sps, pps: &pps, pps2 };
        let sound = match (ash, frames.first(), frames.last()) {
            (Some(sh), Some(f0), Some(f1)) => clip_audio(&sh, f0.index, f1.index, fps),
            _ => vec![],
        };
        let waited = t.elapsed().as_millis();
        let mut done = None;
        let whole = t;
        let t = Instant::now();
        match mp4::write(&path, &info, &frames, &sound) {
            Ok((bytes, path)) => {
                shared2.stats.lock().unwrap().saved = (whole.elapsed().as_millis() as u32, bytes);
                println!(
                "saved {} ({} frames, {:.1} s, {:.1} MB, {} audio frames in {} tracks, waited {waited} ms for audio, write {} ms)",
                path.display(),
                frames.len(),
                F((frames[frames.len() - 1].index - frames[0].index + 1) as f64 / fps as f64),
                F(bytes as f64 / 1e6),
                sound.first().map_or(0, |a| a.frames.len()),
                sound.len(),
                t.elapsed().as_millis()
                );
                crate::log::note(format!(
                    "Clip saved: {:.1} s, {:.1} MB, {} sound tracks, {} ms",
                    F((frames[frames.len() - 1].index - frames[0].index + 1) as f64 / fps as f64), F(bytes as f64 / 1e6), sound.len(), whole.elapsed().as_millis()
                ));
                done = Some(path);
            }
            Err(e) => {
                println!("save failed: {e}");
                crate::log::fault(format!("Clip not saved, {} frames: {e}", frames.len()));
            }
        }
        if let Some(path) = &done {
            // Drives without NTFS cannot keep the label. The clip itself is complete.
            let _ = crate::games::set(path, game.as_deref().unwrap_or(crate::games::DESKTOP));
        }
        saved(&shared2, done);
        drop(open);
    });
}

/// False: start again, the screen is at another graphics card.
fn record(cfg: &Config, shared: &Arc<Shared>) -> Result<bool> {
    if cfg.probe == 2 {
        while !shared.quit.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        return Ok(true);
    }
    let mut screen_nr = shared.screen_nr.load(Ordering::Relaxed);
    let screen = shared.screen.lock().unwrap().clone();
    let mut cap = capture::Capture::new(cfg.fps, cfg.height, !cfg.no_shader, cfg.stretch, &screen)?;
        crate::stamp("capture ready");
    shared.unseen.store(u32::MAX, Ordering::Relaxed);
    if cfg.only_game {
        cap.only(shared.window.load(Ordering::Relaxed));
    }
    if cfg.probe == 3 || cfg.probe == 4 {
        // Measurement only: the Direct3D device without the screen duplication (3), or with it but without calls (4).
        if cfg.probe == 3 {
            cap.close();
        }
        while !shared.quit.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        return Ok(true);
    }
    if cfg.probe == 1 {
        while !shared.quit.load(Ordering::Relaxed) {
            cap.grab(0);
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        return Ok(true);
    }
    let (w, h, fps) = (cap.out_w, cap.out_h, cfg.fps);
    let gop = fps * 2;
    let rc = cfg.rc;
    let mut enc = encoder::Encoder::new(&cap.device, w, h, fps, rc, gop, encoder::pick(cfg.format), &cfg.encoder).inspect_err(|_| cap.keep_device(&screen))?;
        crate::stamp("encoder ready");
    if let RateControl::PeakVbr(mean, _) = rc {
        println!("bitrate limit {:.1} Mbit/s, buffer limit about {:.0} MB", F(mean as f64 / 1e6), F(mean as f64 / 8e6 * cfg.clip_seconds as f64));
    }
    println!("capture {w}x{h} at {fps} fps, encoder: {}, conversion: {}", enc.name, cap.method());
    for n in &enc.notes {
        println!("  {n}");
    }
    crate::log::note(format!(
        "Records {} with {} x {}, {:.0} Hz. Clips: {w} x {h}, {fps} fps. Encoder: {}. Conversion: {}. {}",
        cap.target.trim_start_matches("\\\\.\\"), cap.src_w, cap.src_h, F(cap.hz), enc.name, cap.method(), enc.notes.join(". ")
    ));

    let frames = cfg.clip_seconds as u64 * fps as u64;
    // Without a file the replay stays in RAM.
    let store = if cfg.disk { ring::Store::new().map_err(|e| crate::log::fault(format!("The replay cannot be on the disk, so it is in RAM: {e}"))).ok() } else { None };
    let disk = store.is_some();
    let mut ring = store.map_or_else(|| ring::Ring::new(frames), |s| ring::Ring::on_disk(frames, s));
    {
        let mut s = shared.stats.lock().unwrap();
        *s = Stats {
            video: (w, h, fps),
            encoder: enc.name.clone(),
            limit: if let RateControl::PeakVbr(mean, _) = rc { mean } else { 0 },
            disk,
            saved: s.saved,
            ..Default::default()
        };
    }
    let mut scratch: Vec<u8> = Vec::new();
    let frame_time = 10_000_000 / fps as i64;

    let freq = audio::frequency();
    // It closes itself, also after an error.
    let timer = unsafe { windows::core::Owned::new(CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)?) };
    let start = qpc();
    let mut n: u64 = 0;
    let start_frames = fps as u64 * 5;
    shared.state.store(STATE_RECORDING, Ordering::Relaxed);
    if cfg.test {
        println!("thread recorder {}", unsafe { windows::Win32::System::Threading::GetCurrentThreadId() });
    }
    if let Some(t) = crate::START.get() {
        println!("recording {} ms after program start", t.elapsed().as_millis());
    }

    // The audio thread uses the same start moment. This keeps sound and picture in sync.
    let audio = if cfg.sound.desktop.is_some() || cfg.sound.mic.is_some() {
        let sh = audio::AudioShared::new(cfg.clip_seconds + 4, shared.mic_volume.clone(), &cfg.sound);
        let sh2 = sh.clone();
        sh.game.store(shared.window.load(Ordering::Relaxed), Ordering::Relaxed);
        let wish = cfg.sound.clone();
        let thread = crate::go(move || {
            // After an error the sound starts again. The part between is silent, and all stays in sync.
            while let Err(e) = audio::run(sh2.clone(), start, &wish) {
                eprintln!("audio stopped: {e}");
                crate::log::fault(format!("The sound stopped: {e}"));
                for _ in 0..20 {
                    if !sh2.quit.load(Ordering::Relaxed) {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                }
                if sh2.quit.load(Ordering::Relaxed) {
                    break;
                }
            }
            sh2.quit.store(true, Ordering::Relaxed);
        });
        Some((sh, thread))
    } else {
        None
    };
    // After an error the sound must stop too. The next try starts its own.
    let _quiet = Quiet(audio.as_ref().map(|a| a.0.clone()));
    // The recording from start to stop, and the ones that still write their last part. An error completes them.
    let mut film: Option<film::Film> = None;
    let mut ending: Vec<std::thread::JoinHandle<()>> = vec![];
    let (mut work_sum, mut work_max, mut late_frames, mut new_images) = (0i64, 0i64, 0u64, 0u64);
    // Repeat frames (see h264.rs). `fill` is known after the first keyframe came out of the encoder.
    let mut fill: Option<h264::StreamInfo> = None;
    let mut fill_checked = false;
    let (mut encoded, mut key_at, mut changed_since_key) = (0u64, 0u64, false);
    let mut bytes_total: u64 = 0;
    // Test mode: CPU cycles of this thread, per part of the loop.
    let test = cfg.test;
    let cyc = || -> u64 {
        let mut c = 0u64;
        if !test {
            return 0;
        }
        unsafe {
            QueryThreadCycleTime(windows::Win32::System::Threading::GetCurrentThread(), &mut c);
        }
        c
    };
    // The counters start after the first 5 seconds, so they show the steady state.
    let parts = std::cell::Cell::new([0u64; 5]);
    let counts = std::cell::Cell::new([0u64; 5]);
    let c_last = std::cell::Cell::new(cyc());
    let mark = |i: usize| {
        let c = cyc();
        let (mut p, mut k) = (parts.get(), counts.get());
        p[i] += c - c_last.get();
        k[i] += 1;
        parts.set(p);
        counts.set(k);
        c_last.set(c);
    };

    // Still screen: after some passes without a change, the recorder sleeps until Windows
    // reports a change. It wakes 4 times per second to look at `save` and `quit`.
    const IDLE_PASSES: u32 = 2;
    const IDLE_WAIT_MS: u32 = 250;
    let mut idle_passes = 0u32;
    let mut trimmed = false;
    let tick = |t: i64| ((t - start) as i128 * fps as i128 / freq as i128) as u64;

    // How long the screen is gone, in ms. The time while the PC sleeps does not count.
    let (mut gone, mut pass) = (0, Instant::now());
    let mut stats_at = Instant::now();
    let mut again = false;
    // The last frame number with the game, and if the log has the reason why it is not visible.
    let (mut seen, mut noted) = (None, false);
    // The first frame with a game. Before it the picture is black, so no clip starts earlier.
    let mut first: Option<u64> = None;
    // The frame number at which the user started a recording that waits for its first picture.
    let mut asked: Option<u64> = None;
    crate::log::step("recording");
    while !shared.quit.load(Ordering::Relaxed) {
        shared.beat.fetch_add(1, Ordering::Relaxed);
        let took = std::mem::replace(&mut pass, Instant::now()).elapsed().as_millis().min(300);
        let was = n;
        let before = gone;
        gone = if cap.is_lost() { gone + took } else { 0 };
        if before > 0 && gone == 0 {
            crate::log::note(format!("The picture of the screen is back. The last wait was {before} ms"));
        }
        if gone >= 5000 {
            // On the lock screen there is nothing to record. But when the user is there, a new start can help:
            // after a reset of the graphics driver the old device never works again.
            if desktop_is_open() {
                return Err(windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST.into());
            }
            gone = 0;
        }
        let nr = shared.screen_nr.load(Ordering::Relaxed);
        if nr != screen_nr {
            screen_nr = nr;
            cap.aim(&shared.screen.lock().unwrap());
            idle_passes = 0;
        }
        if cap.elsewhere {
            again = true;
            break;
        }
        if cfg.only_game {
            cap.only(shared.window.load(Ordering::Relaxed));
        }
        let changed;
        let t0;
        // A mirror with repeated pictures still needs the frame clock, or we compare at screen speed.
        let slept = fill.is_some() && idle_passes >= IDLE_PASSES && !cap.repeat && enc.idle();
        if slept {
            // Sleep until the screen changes. When a keyframe of the still screen is due, wake for it.
            let mut wait_ms = IDLE_WAIT_MS;
            if changed_since_key {
                let due = start + ((key_at + gop as u64) as i64 * freq) / fps as i64;
                wait_ms = ((due - qpc()) * 1000 / freq).clamp(1, IDLE_WAIT_MS as i64) as u32;
            }
            mark(0);
            changed = cap.grab(wait_ms);
            mark(1);
            t0 = qpc();
            // All frame numbers up to now are complete: they repeat the last picture.
            n = n.max(tick(t0) + 1);
        } else {
            // Frame n is due at start + n / fps. This keeps a constant frame rate.
            // The frame number always follows the real clock. When the PC is too slow for a
            // frame, that number is left out, and the frame before it stays longer on screen.
            // Thus the clip never plays too fast and the sound stays in sync.
            let on_time = tick(qpc());
            if on_time > n {
                late_frames += on_time - n;
                n = on_time;
            }
            let due = start + (n as i64 * freq) / fps as i64;
            let wait_until = |due: i64| {
                let wait = due - qpc();
                if wait > 0 {
                    let rel = -(wait * 10_000_000 / freq);
                    unsafe {
                        if SetWaitableTimer(*timer, &rel, 0, None, None, false).is_ok() {
                            WaitForSingleObject(*timer, INFINITE);
                        }
                    }
                }
            };
            if let Some(ms) = cap.holds() {
                // Give the image back some ms early and take the first new one: it is the only one that
                // Windows copies for this frame.
                wait_until(due - (ms * freq as f64 / 1000.0) as i64);
                cap.release();
                mark(0);
                changed = cap.grab(((due - qpc()) * 1000 / freq).max(0) as u32 + 1);
                t0 = qpc();
            } else {
                wait_until(due);
                t0 = qpc();
                mark(0);
                changed = cap.grab(0);
            }
            mark(1);
        }
        if n - was > 30 * fps as u64 {
            // The PC was asleep. No clip and no recording may have hours of a still picture in it.
            crate::log::note("The PC was asleep, so the replay starts from zero");
            ring.begin(n);
            // A still screen gets a keyframe too.
            (key_at, changed_since_key) = (0, true);
            if film.is_some() {
                crate::log::note("The recording ended with the sleep");
                shared.film.store(false, Ordering::Relaxed);
                ending.extend(film.take().map(|x| x.stop()));
            }
        }
        if changed {
            new_images += 1;
            idle_passes = 0;
            // Only repeat frames make a picture free, so only then an exact repeat is worth a search.
            if cfg.only_game && fill.is_some() {
                cap.small = if scratch.len() <= 128 { cap.small.saturating_add(1) } else { 0 };
            }
        } else {
            idle_passes = idle_passes.saturating_add(1);
        }
        if !fill_checked && codec::ready(&ring.sps, &ring.pps) {
            fill_checked = true;
            let info = if cfg.no_fill {
                Err("--no-fill".into())
            } else if enc.format != codec::Format::H264 {
                Err(format!("the format is {}", enc.format.name()))
            } else if !enc.can_force {
                Err("no keyframe on request".into())
            } else {
                h264::StreamInfo::parse(&ring.sps, &ring.pps)
            };
            // The encoder has a picture now. From here on an image is only necessary when it is new, so no copy is.
            cap.direct = !cfg.no_direct;
            let line = format!(
                "Capture: {}. Repeat frames: {}",
                if cap.direct { "direct" } else { "copy" },
                info.as_ref().map_or_else(|why| format!("off ({why})"), |_| "on".into())
            );
            println!("{line}");
            crate::log::note(line);
            fill = info.ok();
        }
        let begins = cfg.only_game && changed && first.is_none() && cap.hidden.is_none();
        // A keyframe is due every `gop` frames. On a still screen it is made one time, from the last picture.
        let key_due = encoded == 0 || begins || n.saturating_sub(key_at) >= gop as u64;
        let mut produced = true;
        {
            let format = enc.format;
            let ring = &mut ring;
            let film = &mut film;
            let scratch = &mut scratch;
            let bytes_total = &mut bytes_total;
            let mut sink = |data: &[u8], time: i64| {
                scratch.clear();
                let key = codec::frame(format, data, scratch, &mut ring.sps, &mut ring.pps, &mut ring.vps);
                *bytes_total += scratch.len() as u64;
                let index = ((time + frame_time / 2) / frame_time) as u64;
                let f = mp4::Frame { data: scratch[..].into(), key, index };
                if let Some(x) = film {
                    x.frame(&f);
                }
                ring.push(f);
            };
            if changed || fill.is_none() {
                let keyframe = enc.can_force && key_due;
                if keyframe || encoded == 0 {
                    key_at = n;
                    changed_since_key = false;
                } else {
                    changed_since_key = true;
                }
                encoded += 1;
                // Without a change there can be no image to convert. The encoder still has the last picture.
                if changed || !enc.again(n, keyframe, &mut sink)? {
                    let (sample, tex) = enc.alloc_frame(&mut sink)?;
                    cap.convert(&tex)?;
                    drop(tex);
                    mark(2);
                    // When the shader fails, the game can be hidden only now. Then the last picture stays here too.
                    if cap.hidden.is_none() || !enc.again(n, keyframe, &mut sink)? {
                        enc.encode(&sample, n, keyframe, &mut sink)?;
                    }
                }
                mark(3);
            } else if key_due && changed_since_key && enc.keyframe_again(n, &mut sink)? {
                key_at = n;
                changed_since_key = false;
                encoded += 1;
                mark(3);
            } else {
                // Nothing to encode. Take frames that the encoder finished in the meantime.
                enc.poll(&mut sink)?;
                mark(4);
                // After a sleep without a result, the frame number n is still free.
                produced = !slept;
                if (slept || cap.repeat) && enc.idle() {
                    if let Some(x) = film {
                        x.still(n + produced as u64);
                    }
                }
            }
        }
        // After the conversion: when the shader fails, the game is hidden (see `Capture::convert`).
        if cfg.only_game {
            if cap.hidden.is_none() && (changed || first.is_some()) {
                first.get_or_insert(n);
                (seen, noted) = (Some(n), false);
            }
            let ms = seen.map_or(u32::MAX, |s| (n.saturating_sub(s) * 1000 / fps as u64).min(u32::MAX as u64 - 1) as u32);
            shared.unseen.store(ms, Ordering::Relaxed);
            if let (Some(crate::only::Hidden::Covered(h)), false, true) = (cap.hidden, noted, ms >= 5000) {
                noted = true;
                crate::log::note(format!("Another window hides the game, so the picture stands still: {}", unsafe { crate::only::class_of(h) }));
            }
        }
        let dt = qpc() - t0;
        work_sum += dt;
        work_max = work_max.max(dt);
        if produced {
            n += 1;
        }
        if cfg.trim && !trimmed && n >= start_frames {
            trimmed = true;
            parts.set([0; 5]);
            counts.set([0; 5]);
            // The start used RAM pages that the recorder never touches again
            // (driver and encoder set-up code). Give them back to Windows.
            unsafe {
                let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
            }
        }

        let want = shared.film.load(Ordering::Relaxed);
        let since = if want && film.is_none() { *asked.get_or_insert(n) } else { asked = None; n };
        // A recording starts at the last keyframe. From before the first game, that one is black. But a game that shows
        // nothing for 3 s does not stop the recording.
        let shows = !cfg.only_game || first.is_some_and(|f| ring.newest_key() >= Some(f)) || n - since >= 3 * fps as u64;
        if want && film.is_none() && fill_checked && ring.len() > 0 && shows {
            let s = film::Setup {
                folder: cfg.folder.clone(),
                size: (w, h),
                fps,
                sps: ring.sps.clone(),
                pps: ring.pps.clone(),
                vps: ring.vps.clone(),
                info: fill.clone(),
                audio: audio.as_ref().map(|a| a.0.clone()),
            };
            film = Some(film::Film::start(s, ring.snapshot(n), n, enc.idle(), shared));
        }
        if film.as_ref().map_or(false, |x| !want || x.ended()) {
            ending.retain(|t| !t.is_finished());
            ending.extend(film.take().map(|x| x.stop()));
        }
        shared.film_ms.store(film.as_ref().map_or(0, |x| (n.saturating_sub(x.from) * 1000 / fps as u64) as u32 + 1), Ordering::Relaxed);

        let whole = cfg.clip_seconds as u64 * fps as u64;
        shared.filled.store(((n - ring.from).min(whole) * 1000 / fps as u64) as u32, Ordering::Relaxed);
        // 24 KB is one second of sound.
        shared.size.store((ring.bytes as u64 / 1000) as u32 + cfg.clip_seconds * 24, Ordering::Relaxed);

        if stats_at.elapsed().as_millis() >= 500 {
            stats_at = Instant::now();
            let mut s = shared.stats.lock().unwrap();
            if s.screen != cap.target {
                s.screen = cap.target.clone();
            }
            if s.conversion.is_empty() {
                s.conversion = cap.method();
            }
            s.source = (cap.source().0, cap.source().1, cap.hz);
            s.ms = ((qpc() - start) as i128 * 1000 / freq as i128) as u64;
            (s.frames, s.late, s.images, s.encoded, s.bytes) = (n, late_frames, new_images, encoded, bytes_total);
            (s.ring, s.ram, s.lost) = (ring.bytes, ring.ram, cap.lost_count);
            if let Some((a, _)) = &audio {
                a.game.store(shared.window.load(Ordering::Relaxed), Ordering::Relaxed);
                let r = a.rings.lock().unwrap();
                (s.sound, s.tracks) = (r.iter().map(|r| r.bytes()).sum(), r.len());
                (s.opens, s.jumps) = (a.opens.load(Ordering::Relaxed), a.resyncs.load(Ordering::Relaxed));
                (s.missing, s.opening) = (a.missing.load(Ordering::Relaxed), a.opening.load(Ordering::Relaxed));
                s.devices.clone_from(&a.devices.lock().unwrap());
            }
        }

        save_clip(cfg, shared, &ring, first.unwrap_or(0), n, (w, h), fill.as_ref(), audio.as_ref().map(|a| &a.0));
    }
    // The user can ask for a clip at the same moment as for the end.
    save_clip(cfg, shared, &ring, first.unwrap_or(0), n, (w, h), fill.as_ref(), audio.as_ref().map(|a| &a.0));

    let secs = (qpc() - start) as f64 / freq as f64;
    let ms = |v: i64| v as f64 * 1000.0 / freq as f64;
    let made = n - late_frames;
    println!("frames {made} in {:.1} s ({:.2} fps), left out {late_frames}, new screen images {new_images}, encoded {encoded}", F(secs), F(made as f64 / secs));
    let (p, k) = (parts.get(), counts.get());
    let each = |i: usize| p[i] / k[i].max(1) / 1000;
    println!(
        "after 5 s, thousand cycles per call (calls): wait {} ({}) grab {} ({}) convert {} ({}) encode {} ({}) poll {} ({}), sum {} million",
        each(0), k[0], each(1), k[1], each(2), k[2], each(3), k[3], each(4), k[4],
        p.iter().sum::<u64>() / 1_000_000
    );
    println!("work per frame: mean {:.2} ms, max {:.2} ms", F(ms(work_sum) / made.max(1) as f64), F(ms(work_max)));
    println!(
        "mean bitrate {:.2} Mbit/s, buffer {} frames, {:.1} MB, capture lost {} times, first image by screenshot {} times",
        F(bytes_total as f64 * 8.0 / secs / 1e6),
        ring.len(),
        F(ring.bytes as f64 / 1e6),
        cap.lost_count,
        cap.shots
    );
    // The recording needs the last sound, so it ends first.
    ending.extend(film.take().map(|x| x.stop()));
    for t in ending {
        // The files go to a slow disk: this is no hang.
        while !t.is_finished() {
            shared.beat.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    // A clip that starts its save now needs the last sound too. It waits up to 600 ms for it.
    let t = Instant::now();
    while audio.is_some() && *OPEN.0.lock().unwrap() > 0 && t.elapsed().as_millis() < 700 {
        shared.beat.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if let Some((sh, thread)) = audio {
        sh.quit.store(true, Ordering::Relaxed);
        sh.wake();
        let _ = thread.join();
        let rings = sh.rings.lock().unwrap();
        println!(
            "audio: buffer {:.2} MB, device opens {}, position jumps {}, late packets {}",
            F(rings.iter().map(|r| r.bytes()).sum::<usize>() as f64 / 1e6),
            sh.opens.load(Ordering::Relaxed),
            sh.resyncs.load(Ordering::Relaxed),
            sh.late.load(Ordering::Relaxed)
        );
    }
    drop(enc);
    drop(cap);
    Ok(!again)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard() {
        let mut g = Guard::default();
        // A slow start is no alarm.
        assert_eq!(g.look(STATE_STARTING, 0, 0), None);
        assert_eq!(g.look(STATE_RECORDING, 0, 5), None);
        // An error: one message, not one for each try. Then one message when it records again.
        assert_eq!(g.look(STATE_ERROR, 1, 9), Some(Alarm::Stopped));
        assert_eq!(g.look(STATE_ERROR, 2, 12), None);
        assert_eq!(g.look(STATE_RECORDING, 2, 20), Some(Alarm::Again));
        assert_eq!(g.look(STATE_RECORDING, 2, 30), None);
        // So short that the stop was not seen: the buffer is empty all the same.
        assert_eq!(g.look(STATE_RECORDING, 3, 40), Some(Alarm::Again));
        // No beat for 8 seconds.
        for _ in 0..3 {
            assert_eq!(g.look(STATE_RECORDING, 3, 40), None);
        }
        assert_eq!(g.look(STATE_RECORDING, 3, 40), Some(Alarm::Hangs));
        assert_eq!(g.look(STATE_STARTING, 0, 2), None);
        assert_eq!(g.look(STATE_RECORDING, 0, 9), Some(Alarm::Again));
        assert_eq!(g.look(STATE_RECORDING, 0, 11), None);
    }

    /// Records the screen for 2 s. Two clips get the same name, and the second one is asked for in the moment of the end.
    #[test]
    #[ignore]
    fn save_at_the_end() {
        let folder = std::env::temp_dir().join(format!("openclip-end-{}", std::process::id()));
        for disk in [false, true] {
            let cfg = Config {
                fps: 60, clip_seconds: 5, rc: RateControl::mean(12), encoder: String::new(), format: 0, height: 0, stretch: false, folder: folder.clone(), sound: audio::Wish { desktop: Some(String::new()), ..Default::default() },
                disk, only_game: false, test: false, probe: 0, trim: false, no_fill: false, no_direct: false, no_shader: false,
            };
            let shared = Shared::new();
            *shared.name.lock().unwrap() = Naming { pattern: "same".into(), date: 0, folders: false };
            let s = shared.clone();
            let t = std::thread::spawn(move || run(cfg, s));
            while shared.filled.load(Ordering::Relaxed) < 2000 {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            shared.save.store(5, Ordering::Relaxed);
            while shared.save.load(Ordering::Relaxed) > 0 {
                std::thread::yield_now();
            }
            shared.save.store(5, Ordering::Relaxed);
            shared.quit.store(true, Ordering::Relaxed);
            t.join().unwrap();
            wait_for_saves(std::time::Duration::from_secs(20));
            let mut done: Vec<PathBuf> = RESULTS.lock().unwrap().drain(..).map(|r| r.unwrap()).collect();
            done.sort();
            done.dedup();
            assert_eq!(done.len(), 2);
            for p in &done {
                let len = unsafe { crate::media::seconds(p) }.unwrap();
                println!("{}: {len:.2} s, {} bytes", p.display(), std::fs::metadata(p).unwrap().len());
                assert!(len > 1.9);
            }
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }

    /// A short clip starts at the last keyframe before its start, not at the start of the buffer.
    #[test]
    fn short_clip_of_a_long_buffer() {
        let mut ring = ring::Ring::new(600);
        for i in 0..1000u64 {
            ring.push(mp4::Frame { data: [0u8][..].into(), key: i % 120 == 0, index: i });
        }
        let part = |from: u64| ring.snapshot(from).first().map(|f| f.index);
        assert_eq!((part(900), part(840), part(839), part(400), part(0)), (Some(840), Some(840), Some(720), Some(360), Some(360)));
    }
}
