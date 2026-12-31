//! Audio: desktop sound (WASAPI loopback) and optional microphone,
//! mixed to one 48 kHz stereo stream and encoded to AAC.
//!
//! When a voice chat program runs or the microphone is on, there are also separate streams for
//! the game (all sound without the voice chat), the voice chat and the microphone.
//!
//! Sync rule: the audio stream is a line of samples that starts at the same
//! moment as video frame 0. Each captured packet has a time stamp. The mixer
//! puts the packet at the sample position of that time. Positions without
//! a packet stay silent. Thus silence gaps and lost devices cannot shift the sound.

use crate::aac::Aac;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::{implement, Interface, Result, HRESULT, PCWSTR};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

pub const RATE: i64 = 48000;
/// Samples in one AAC frame.
pub const FRAME: i64 = 1024;
/// The decoder gives input sample s at position s + AAC_DELAY. Measured as 0 with the test below.
pub const AAC_DELAY: i64 = 0;
pub const AAC_BITRATE: u32 = 160_000;
/// One AAC frame (LC, stereo) that decodes to silence. The audio thread uses it for
/// silence and does not run the encoder then. The test `silent_frame_file` checks it.
pub const SILENT_FRAME: [u8; 9] = [0x21, 0x00, 0x49, 0x90, 0x02, 0x19, 0x00, 0x23, 0x80];
/// The encoder must get this number of silent frames before the audio thread stops it.
/// Then the encoder holds no sound from before, and the change is not audible.
const SILENT_BEFORE_SKIP: u32 = 4;

/// The last seconds of AAC frames. Frame k has the number `first + position`.
pub struct AudioRing {
    frames: VecDeque<Arc<[u8]>>,
    pub first: u64,
    max: usize,
}

impl AudioRing {
    /// Another ring for the same time. With `same` it holds the same sound, else silence.
    pub fn twin(&self, same: bool) -> AudioRing {
        let silent: Arc<[u8]> = Arc::from(&SILENT_FRAME[..]);
        let frames = if same { self.frames.clone() } else { self.frames.iter().map(|_| silent.clone()).collect() };
        AudioRing { frames, first: self.first, max: self.max }
    }
    /// Silence until frame `end`.
    fn fill(&mut self, end: u64) {
        while self.end() < end {
            self.push(Arc::from(&SILENT_FRAME[..]));
        }
    }
    pub fn push(&mut self, f: Arc<[u8]>) {
        self.frames.push_back(f);
        if self.frames.len() > self.max {
            self.frames.pop_front();
            self.first += 1;
        }
    }
    pub fn end(&self) -> u64 {
        self.first + self.frames.len() as u64
    }
    /// Frames `from..to` that are in the buffer. Returns the number of the first one.
    pub fn range(&self, from: u64, to: u64) -> (u64, Vec<Arc<[u8]>>) {
        let a = from.max(self.first);
        let b = to.min(self.end());
        if b <= a {
            return (a, Vec::new());
        }
        (a, self.frames.range((a - self.first) as usize..(b - self.first) as usize).cloned().collect())
    }
    pub fn bytes(&self) -> usize {
        self.frames.iter().map(|f| f.len()).sum()
    }
}

/// The names of the separate tracks in a clip. The editor finds them by these names.
pub const PARTS: [&str; 3] = ["Game", "Voice", "Microphone"];

#[derive(Default)]
pub struct AudioShared {
    /// The mix of all sound, then the separate parts. The parts are only there when there is more than one source.
    pub rings: Mutex<Vec<AudioRing>>,
    pub quit: AtomicBool,
    /// Times a source jumped to a new position (after silence or a glitch).
    pub resyncs: AtomicU32,
    /// Packets that came too late for the mixer.
    pub late: AtomicU32,
    /// Times a device was opened.
    pub opens: AtomicU32,
    /// The audio thread. `wake` ends its sleep.
    waker: Mutex<Option<std::thread::Thread>>,
    /// The ids of the devices in use: desktop sound, microphone.
    pub devices: Mutex<[String; 2]>,
    /// The sources without a device now: 1 = desktop sound, 2 = microphone.
    pub missing: AtomicU32,
    /// Windows did not answer yet to the open of a device.
    pub opening: AtomicBool,
    /// Loudness of the microphone in percent. It can change while the recorder runs.
    mic_volume: Arc<AtomicU32>,
}

impl AudioShared {
    pub fn new(seconds: u32, mic_volume: Arc<AtomicU32>) -> Arc<Self> {
        Arc::new(AudioShared {
            rings: Mutex::new(vec![AudioRing { frames: VecDeque::new(), first: 0, max: (seconds as i64 * RATE / FRAME + 2) as usize }]),
            mic_volume,
            ..Default::default()
        })
    }

    /// Make the audio thread work now. A save uses this: it wants the newest sound at once.
    pub fn wake(&self) {
        if let Some(t) = self.waker.lock().unwrap().as_ref() {
            t.unpark();
        }
    }

    /// The newest sound is some 100 ms behind the picture. Wait for the frame before `end`, but not long.
    pub fn wait_until(&self, end: u64) {
        let t = std::time::Instant::now();
        while self.rings.lock().unwrap()[0].end() < end && t.elapsed().as_millis() < 600 && !self.quit.load(Ordering::Relaxed) {
            // The audio thread sleeps up to 250 ms. Wake it, so it gives the newest sound now.
            self.wake();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

/// One second of the sound of one source, addressed by the absolute sample position.
struct Lane {
    buf: Vec<i16>,
    /// The position after the last sample that is not zero.
    sound_end: i64,
    /// All positions before this one are final and were given to the encoder.
    flushed: i64,
    /// Position of the next sample when the stream continues without a gap.
    next: i64,
    /// A new source starts here. What it has from before is there already.
    floor: i64,
}

impl Lane {
    fn new(flushed: i64) -> Self {
        Lane { buf: vec![0; RATE as usize * 2], sound_end: 0, flushed, next: i64::MIN / 2, floor: 0 }
    }

    /// The next packet comes from another source. It takes over where this one ends.
    fn follow(&mut self) {
        self.floor = self.next;
        self.next = i64::MIN / 2;
    }

    /// One packet. `at` is the position of its time stamp. `data` is None for silence.
    fn packet(&mut self, at: i64, frames: i64, data: Option<&[i16]>, sh: &AudioShared) {
        // Small differences are clock jitter. A large one is a real gap.
        if (at - self.next).abs() > RATE / 50 {
            self.next = at;
            sh.resyncs.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(d) = data {
            if !self.add(self.next, d) {
                sh.late.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.next += frames;
    }

    fn add(&mut self, pos: i64, data: &[i16]) -> bool {
        let mut all = true;
        for (i, s) in data.chunks_exact(2).enumerate() {
            let p = pos + i as i64;
            if p < self.floor {
                continue;
            }
            if p < self.flushed || p >= self.flushed + RATE {
                all = false;
                continue;
            }
            if s[0] != 0 || s[1] != 0 {
                let idx = (p % RATE) as usize * 2;
                self.buf[idx] = s[0];
                self.buf[idx + 1] = s[1];
                self.sound_end = self.sound_end.max(p + 1);
            }
        }
        all
    }
    /// Take the next frame. Returns false when the frame is silence (`out` is not written then).
    fn take(&mut self, out: &mut [i16]) -> bool {
        if self.sound_end <= self.flushed {
            self.flushed += FRAME;
            return false;
        }
        for i in 0..FRAME {
            let idx = ((self.flushed + i) % RATE) as usize * 2;
            for k in 0..2 {
                out[i as usize * 2 + k] = std::mem::take(&mut self.buf[idx + k]);
            }
        }
        self.flushed += FRAME;
        true
    }
}

struct Source {
    flow: EDataFlow,
    /// The id of the device that the user wants. Empty = the default device.
    want: String,
    client: Option<(IAudioClient, IAudioCaptureClient)>,
    dev_id: String,
    check_at: i64,
    /// The result of a device open that runs on a helper thread.
    pending: Option<crate::queue::Receiver<std::result::Result<Opened, Failed>>>,
}

/// Windows tells us when the user changes the default device. Its flag goes to true then.
#[implement(IMMNotificationClient)]
struct DeviceNews(Arc<AtomicBool>);

impl IMMNotificationClient_Impl for DeviceNews_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> {
        self.0.store(true, Ordering::Relaxed);
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, _: EDataFlow, _: ERole, _: &PCWSTR) -> Result<()> {
        self.0.store(true, Ordering::Relaxed);
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

/// The list of devices with its messages. They end also when the audio thread stops with an error.
struct Listen(IMMDeviceEnumerator, IMMNotificationClient, bool);

impl Listen {
    unsafe fn new(moved: &Arc<AtomicBool>) -> Result<Listen> {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let news = DeviceNews(moved.clone()).into();
        // Without the messages the look at the device stays at one per second.
        let told = en.RegisterEndpointNotificationCallback(&news).is_ok();
        Ok(Listen(en, news, told))
    }
}

impl Drop for Listen {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.UnregisterEndpointNotificationCallback(&self.1);
        }
    }
}

unsafe fn default_device(en: &IMMDeviceEnumerator, flow: EDataFlow) -> Result<(IMMDevice, String)> {
    with_id(en.GetDefaultAudioEndpoint(flow, eConsole)?)
}

/// The device with this id. While it is not there, the default device takes its place.
unsafe fn device(en: &IMMDeviceEnumerator, flow: EDataFlow, want: &str) -> Result<(IMMDevice, String)> {
    if !want.is_empty() {
        let id = crate::app::wide(want);
        if let Some(d) = en.GetDevice(PCWSTR(id.as_ptr())).ok().filter(|d| d.GetState() == Ok(DEVICE_STATE_ACTIVE)) {
            return with_id(d);
        }
    }
    default_device(en, flow)
}

/// All devices that are there now: the id, and the name for people. True = microphones.
pub fn devices(mic: bool) -> Vec<(String, String)> {
    unsafe {
        let list = || -> Result<Vec<(String, String)>> {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let all = en.EnumAudioEndpoints(if mic { eCapture } else { eRender }, DEVICE_STATE_ACTIVE)?;
            let mut v = vec![];
            for i in 0..all.GetCount()? {
                let (d, id) = with_id(all.Item(i)?)?;
                let name = name_of(&d)?;
                v.push((id, name));
            }
            Ok(v)
        };
        list().unwrap_or_default()
    }
}

/// The name for people.
unsafe fn name_of(dev: &IMMDevice) -> Result<String> {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::System::Com::STGM_READ;
    Ok(dev.OpenPropertyStore(STGM_READ)?.GetValue(&PKEY_Device_FriendlyName)?.to_string())
}

unsafe fn with_id(dev: IMMDevice) -> Result<(IMMDevice, String)> {
    let p = dev.GetId()?;
    let id = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const _));
    Ok((dev, id))
}

/// An open capture device, and its id. The COM objects are free-threaded, thus a move to another thread is safe.
struct Opened(IAudioClient, IAudioCaptureClient, String);
unsafe impl Send for Opened {}

/// Open the device. This can take many seconds on some PCs (measured: up to 14 s).
/// Thus it runs on a short helper thread, and the mixer continues with silence.
/// An error comes with the call that failed: many of them can give the same number.
fn open_device(flow: EDataFlow, want: &str) -> std::result::Result<Opened, Failed> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let mut step = "MMDeviceEnumerator";
        let r = open_device_inner(flow, want, &mut step).map_err(|e| (step, e));
        CoUninitialize();
        r
    }
}

type Failed = (&'static str, windows::core::Error);

fn no_device((step, e): &Failed) -> String {
    format!("no device works now: {step}: {e}")
}

/// For a new process: which devices does it get? The same bits as in `AudioShared::missing`.
pub fn hears(desktop: Option<&str>, mic: Option<&str>) -> u32 {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let works = |flow, want: Option<&str>| want.map_or(false, |w| open_device(flow, w).is_ok()) as u32;
    works(eRender, desktop) | works(eCapture, mic) << 1
}

/// Open the speakers and close them. While the audio service of Windows hangs, this does not come back.
pub fn knock() {
    let _ = open_device(eRender, "");
}

/// For the log: the name of the device with this id, or why there is none.
fn note_device(flow: EDataFlow, id: std::result::Result<String, Failed>) {
    if !crate::log::is_on() {
        return;
    }
    let what = if flow == eRender { "Desktop sound" } else { "Microphone" };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let name = |id: &str| -> Result<String> {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            name_of(&en.GetDevice(&windows::core::HSTRING::from(id))?)
        };
        crate::log::note(match id {
            Ok(id) => format!("{what}: {}", name(&id).unwrap_or("a device without a name".into())),
            Err(e) => format!("{what}: {}", no_device(&e)),
        });
        CoUninitialize();
    }
}

unsafe fn open_device_inner(flow: EDataFlow, want: &str, step: &mut &'static str) -> Result<Opened> {
    {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        *step = "GetDefaultAudioEndpoint";
        let (dev, id) = device(&en, flow, want)?;
        *step = "Activate";
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        // Windows converts the device format to our format.
        let wfx = FORMAT;
        let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if flow == eRender {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        *step = "Initialize";
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 10_000_000, 0, &wfx, None)?;
        *step = "GetService";
        let cap: IAudioCaptureClient = client.GetService()?;
        *step = "Start";
        client.Start()?;
        Ok(Opened(client, cap, id))
    }
}

const FORMAT: WAVEFORMATEX = WAVEFORMATEX {
    wFormatTag: 1,
    nChannels: 2,
    nSamplesPerSec: RATE as u32,
    nAvgBytesPerSec: RATE as u32 * 4,
    nBlockAlign: 4,
    wBitsPerSample: 16,
    cbSize: 0,
};

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Ready(crate::queue::Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Ready_Impl {
    fn ActivateCompleted(&self, _: Option<&IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

/// Only the sound of one program with all its processes (`only`), or all sound without that program.
/// Windows 10 from version 2004 can do this.
fn open_program(pid: u32, only: bool) -> Result<Opened> {
    /// A PROPVARIANT with a block of bytes. The `windows` crate cannot make this kind.
    #[repr(C)]
    struct Blob {
        vt: u16,
        zero: [u16; 3],
        size: u32,
        data: *const AUDIOCLIENT_ACTIVATION_PARAMS,
    }
    unsafe {
        let p = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: if only { PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } else { PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE },
                },
            },
        };
        let v = Blob { vt: 65, zero: [0; 3], size: std::mem::size_of_val(&p) as u32, data: &p };
        let (tx, rx) = crate::queue::channel();
        let done: IActivateAudioInterfaceCompletionHandler = Ready(tx).into();
        let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&v as *const Blob as *const _), &done)?;
        if rx.recv_timeout(std::time::Duration::from_secs(10)).is_err() {
            return Err(AUDCLNT_E_SERVICE_NOT_RUNNING.into());
        }
        let (mut hr, mut what) = (HRESULT(0), None);
        op.GetActivateResult(&mut hr, &mut what)?;
        hr.ok()?;
        let client: IAudioClient = what.ok_or(windows::core::Error::from(AUDCLNT_E_SERVICE_NOT_RUNNING))?.cast()?;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 10_000_000, 0, &FORMAT, None)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        Ok(Opened(client, cap, pid.to_string()))
    }
}

/// Programs for voice chat. Their sound gets its own track.
const VOICE: [&str; 9] = ["discord.exe", "discordptb.exe", "discordcanary.exe", "vesktop.exe", "teamspeak.exe", "ts3client_win64.exe", "mumble.exe", "guilded.exe", "skype.exe"];

/// The first process of the voice chat program that runs. The others are its children.
/// One call to Windows for the list of all processes, and no text conversion: the recorder does this
/// for its whole life. The documented way (Toolhelp) makes a copy of the list first.
fn voice_program() -> Option<u32> {
    first_of(&VOICE)
}

fn first_of(names: &[&str]) -> Option<u32> {
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQuerySystemInformation(class: u32, out: *mut u64, len: u32, need: *mut u32) -> i32;
    }
    const PROCESSES: u32 = 5;
    const TOO_SMALL: i32 = 0xC0000004u32 as i32;
    // The start of SYSTEM_PROCESS_INFORMATION, 64 bit.
    #[repr(C)]
    struct Entry {
        next: u32,
        threads: u32,
        times: [i64; 6],
        name_bytes: u16,
        name_room: u16,
        name: *const u16,
        priority: i32,
        pid: usize,
        parent: usize,
    }
    // Large enough for some 500 processes, so one call is enough. Only the used part costs RAM, and only now.
    let mut buf: Vec<u64> = Vec::with_capacity(128 * 1024);
    let mut need = 0u32;
    // New processes can come between two calls.
    let mut tries = 0;
    loop {
        let r = unsafe { NtQuerySystemInformation(PROCESSES, buf.as_mut_ptr(), buf.capacity() as u32 * 8, &mut need) };
        if r >= 0 {
            break;
        }
        tries += 1;
        if r != TOO_SMALL || tries > 4 {
            return None;
        }
        buf = Vec::with_capacity(need as usize / 8 + 4096);
    }
    let same = |a: &[u16], b: &str| a.len() == b.len() && a.iter().zip(b.bytes()).all(|(x, y)| *x < 128 && (*x as u8).eq_ignore_ascii_case(&y));
    let mut found: Vec<(u32, u32)> = vec![];
    let mut at = buf.as_ptr() as *const u8;
    loop {
        // Windows aligns each entry to 8 bytes.
        let e = unsafe { &*(at as *const Entry) };
        if !e.name.is_null() {
            let name = unsafe { std::slice::from_raw_parts(e.name, e.name_bytes as usize / 2) };
            if names.iter().any(|v| same(name, v)) {
                found.push((e.pid as u32, e.parent as u32));
            }
        }
        if e.next == 0 {
            break;
        }
        at = unsafe { at.add(e.next as usize) };
    }
    found.iter().find(|p| !found.iter().any(|q| q.0 == p.1)).map(|p| p.0)
}

impl Source {
    fn new(flow: EDataFlow, want: &str) -> Self {
        Source { flow, want: want.into(), client: None, dev_id: String::new(), check_at: 0, pending: None }
    }

    /// Move all waiting packets to the lane. `to_pos` converts a time stamp to a sample position.
    /// `copy` gets the same sound.
    unsafe fn poll(&mut self, lane: &mut Lane, mut copy: Option<&mut Lane>, to_pos: &dyn Fn(i64) -> i64, now_100ns: i64, sh: &AudioShared) -> Result<()> {
        let Some((_, cap)) = self.client.as_ref() else { return Ok(()) };
        packets(cap, now_100ns, &mut |ts, frames, data| {
            lane.packet(to_pos(ts), frames, data, sh);
            if let Some(c) = &mut copy {
                c.packet(to_pos(ts), frames, data, sh);
            }
        })
    }
}

/// Take all waiting packets: time stamp, number of samples, sound (None = silence).
unsafe fn packets(cap: &IAudioCaptureClient, now_100ns: i64, f: &mut dyn FnMut(i64, i64, Option<&[i16]>)) -> Result<()> {
    while cap.GetNextPacketSize()? > 0 {
        let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut(), 0u32, 0u32, 0u64);
        cap.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
        let mut ts = qpc as i64;
        if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 || ts == 0 {
            ts = now_100ns - frames as i64 * 10_000_000 / RATE;
        }
        let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
        f(ts, frames as i64, (!silent).then(|| std::slice::from_raw_parts(data as *const i16, frames as usize * 2)));
        cap.ReleaseBuffer(frames)?;
    }
    Ok(())
}

/// Packets that wait for the audio thread: (voice chat, time stamp, number of samples, place in `pcm` or None for silence).
#[derive(Default)]
struct Waiting {
    list: Vec<(bool, i64, i64, Option<usize>)>,
    pcm: Vec<i16>,
}

/// How many samples `late` is behind `sound`, from -50 to 50 ms. Both are stereo with the same length.
/// None when it is too quiet or not clear.
fn lag(sound: &[i16], late: &[i16]) -> Option<i64> {
    const MOST: usize = 2400;
    const STEP: usize = 8;
    let n = sound.len().min(late.len()) / 2;
    if n < MOST * 4 {
        return None;
    }
    // Silence has no match. A voice chat program can be open for hours without a sound, so this must be cheap.
    // The limit is the one of `equal` below: with less energy in all samples, no part can have more.
    let quiet = |v: &[i16]| {
        let e: i64 = v[..n * 2].chunks_exact(2).map(|s| (s[0] as i64 + s[1] as i64).pow(2)).sum();
        e < 4 * (n - 2 * (MOST + 12)) as i64
    };
    if quiet(sound) || quiet(late) {
        return None;
    }
    let mono = |v: &[i16]| v.chunks_exact(2).map(|s| s[0] as f32 + s[1] as f32).collect::<Vec<f32>>();
    let (a, b) = (mono(sound), mono(late));
    // How equal are they, when `late` moves by `lag`?
    let equal = |a: &[f32], b: &[f32], most: usize, lag: i64| {
        let from = most as i64;
        let x = &a[most..a.len() - most];
        let y = &b[(from + lag) as usize..][..x.len()];
        let (mut xy, mut xx, mut yy) = (0f32, 0f32, 0f32);
        for (x, y) in x.iter().zip(y) {
            (xy, xx, yy) = (xy + x * y, xx + x * x, yy + y * y);
        }
        if xx.min(yy) / (x.len() as f32) < 4.0 { 0.0 } else { xy / (xx * yy).sqrt() }
    };
    let best = |v: &mut dyn Iterator<Item = (i64, f32)>| v.max_by(|x, y| x.1.total_cmp(&y.1));
    // First with 1/8 of the samples, then exactly.
    let few = |v: &[f32]| v[..n].chunks_exact(STEP).map(|c| c.iter().sum::<f32>() / STEP as f32).collect::<Vec<_>>();
    let (fa, fb) = (few(&a), few(&b));
    let most = (MOST / STEP) as i64;
    let near = best(&mut (-most..=most).map(|l| (l, equal(&fa, &fb, most as usize, l))))?.0 * STEP as i64;
    let l = best(&mut (near - 12..=near + 12).map(|l| (l, equal(&a[..n], &b[..n], MOST + 12, l))))?;
    (l.1 > 0.9).then_some(l.0)
}

/// Takes the sound of the voice chat program and the sound of all others, each alone.
/// Windows keeps only 30 ms of this sound (measured, no setting changes it). Thus a small thread
/// gets it often, and the audio thread can sleep as before.
struct Pump {
    pid: u32,
    waiting: Arc<Mutex<Waiting>>,
    quit: Arc<AtomicBool>,
    /// 0 = it starts, 1 = it works, 2 = it does not work or the program is gone.
    state: Arc<AtomicU32>,
}

impl Pump {
    /// Less than half of what Windows keeps.
    const EVERY_MS: i64 = 14;

    fn start(pid: u32) -> Pump {
        let p = Pump { pid, waiting: Default::default(), quit: Default::default(), state: Default::default() };
        let (waiting, quit, state) = (p.waiting.clone(), p.quit.clone(), p.state.clone());
        crate::go(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if let Err(e) = Pump::run(pid, &waiting, &quit, &state) {
                println!("voice chat track: {e}");
                crate::log::note(format!("Voice chat has no track of its own: {e}"));
            }
            state.store(2, Ordering::Relaxed);
            CoUninitialize();
        });
        p
    }

    unsafe fn run(pid: u32, waiting: &Mutex<Waiting>, quit: &AtomicBool, state: &AtomicU32) -> Result<()> {
        use windows::core::Owned;
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::*;
        let program = Owned::new(OpenProcess(PROCESS_SYNCHRONIZE, false, pid)?);
        let timer = Owned::new(CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)?);
        let both = [open_program(pid, true)?, open_program(pid, false)?];
        // It works some microseconds each time. When it comes late because of a game, sound is lost.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        let freq = frequency();
        state.store(1, Ordering::Relaxed);
        while !quit.load(Ordering::Relaxed) {
            SetWaitableTimer(*timer, &(-Self::EVERY_MS * 10_000), 0, None, None, false)?;
            // The wait also ends when the program ends.
            if WaitForMultipleObjects(&[*program, *timer], false, INFINITE) == WAIT_OBJECT_0 {
                break;
            }
            let now = (qpc() as i128 * 10_000_000 / freq as i128) as i64;
            let mut w = waiting.lock().unwrap();
            // Nobody takes it: the audio thread hangs.
            if w.pcm.len() > RATE as usize * 8 {
                *w = Default::default();
            }
            for (o, voice) in both.iter().zip([true, false]) {
                packets(&o.1, now, &mut |ts, n, data| {
                    // Windows adds noise of 1 of 32768 to silence. Silence must cost nothing.
                    let data = data.filter(|d| d.iter().any(|x| x.unsigned_abs() > 1));
                    let at = data.map(|d| {
                        w.pcm.extend_from_slice(d);
                        w.pcm.len() - d.len()
                    });
                    w.list.push((voice, ts, n, at));
                })?;
            }
        }
        both.iter().for_each(|o| drop(o.0.Stop()));
        let mut c = 0u64;
        crate::recorder::QueryThreadCycleTime(GetCurrentThread(), &mut c);
        println!("voice chat pump: {} million cycles", c / 1_000_000);
        Ok(())
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
    }
}

/// The encoder with the silence rule: silence costs no encoder work.
pub struct Coder {
    aac: Aac,
    silent: Arc<[u8]>,
    silent_run: u32,
}

impl Coder {
    pub fn new() -> Result<Self> {
        Ok(Coder { aac: Aac::new(AAC_BITRATE)?, silent: Arc::from(&SILENT_FRAME[..]), silent_run: 0 })
    }
    /// For a part that starts with silence. The first frames of a new encoder are not `SILENT_FRAME`.
    pub fn new_quiet() -> Result<Self> {
        Ok(Coder { silent_run: SILENT_BEFORE_SKIP, ..Self::new()? })
    }
    /// True when the encoder holds only silence. Then silent frames do not go through it.
    pub fn quiet(&self) -> bool {
        self.silent_run >= SILENT_BEFORE_SKIP
    }
    /// One frame of 1024 stereo samples. `sound` is false when the frame is silence (`pcm` is not read then).
    pub fn frame(&mut self, pcm: &mut [i16], sound: bool, out: &mut dyn FnMut(Arc<[u8]>)) -> Result<()> {
        if sound {
            self.silent_run = 0;
        } else if self.quiet() {
            out(self.silent.clone());
            return Ok(());
        } else {
            self.silent_run += 1;
            pcm.fill(0);
        }
        self.aac.encode(pcm, &mut |f| out(Arc::from(f)))
    }
}

/// Give the microphone its loudness in percent. Returns false when nothing is left.
fn mic_level(pcm: &mut [i16], percent: u32) -> bool {
    if percent != 100 {
        for x in pcm.iter_mut() {
            *x = (crate::cut::louder(*x as f32 / 32768.0, percent as f32 / 100.0) * 32767.0) as i16;
        }
    }
    percent > 0
}

/// The exact clock of Windows, and how many steps it makes in a second.
pub fn qpc() -> i64 {
    let mut v = 0;
    unsafe {
        let _ = QueryPerformanceCounter(&mut v);
    }
    v
}

pub fn frequency() -> i64 {
    let mut v = 0;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut v);
    }
    v
}

/// The audio thread. `start_qpc` is the moment of video frame 0.
/// `desktop` and `mic`: None = off, else the id of the device (empty = the default one).
pub fn run(sh: Arc<AudioShared>, start_qpc: i64, desktop: Option<&str>, mic: Option<&str>) -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        // All COM objects are gone when `run_inner` returns. Then COM can close.
        let r = run_inner(sh, start_qpc, desktop, mic);
        CoUninitialize();
        r
    }
}

fn run_inner(sh: Arc<AudioShared>, start_qpc: i64, desktop: Option<&str>, mic: Option<&str>) -> Result<()> {
    println!("thread audio {}", unsafe { windows::Win32::System::Threading::GetCurrentThreadId() });
    unsafe {
        let freq = frequency();
        *sh.waker.lock().unwrap() = Some(std::thread::current());
        let moved = Arc::new(AtomicBool::new(false));
        let mut list = Listen::new(&moved)?;
        // No device worked. When Windows starts its audio service again, the list from before can stay dead.
        let mut stale = false;
        let mut coder = Coder::new()?;
        // The game or all desktop sound, and the microphone, with their lanes. Lane 1 is the voice chat.
        let mut sources: Vec<(Source, usize)> = Vec::new();
        if let Some(d) = desktop {
            sources.push((Source::new(eRender, d), 0));
        }
        if let Some(m) = mic {
            sources.push((Source::new(eCapture, m), 2));
        }
        let flushed = {
            // After an error the rings can end at different places.
            let mut r = sh.rings.lock().unwrap();
            let end = r.iter().map(|r| r.end()).max().unwrap_or(0);
            r.iter_mut().for_each(|r| r.fill(end));
            end as i64 * FRAME
        };
        let mut lanes = [0, 1, 2].map(|_| Lane::new(flushed));
        let mut coders: Vec<Coder> = vec![];
        let mut pump: Option<Pump> = None;
        // The pump gives the sound of the game and of the voice chat.
        let mut apart = false;
        // Its time stamps are 20 to 30 ms late, and not the same after each start. So first both sources run,
        // and the difference is measured: game and voice from the pump, then the device.
        let mut probe: Option<[Lane; 3]> = None;
        let mut late = 0;
        let mut search_at = 0;
        // Desktop sound since the last search. Without sound there is nothing to separate.
        let mut heard = false;
        // A program whose sound Windows does not give.
        let mut refused = 0;
        // After an error the parts are there already.
        let mut split = sh.rings.lock().unwrap().len() > 1;

        let mut pcm = [0i16; FRAME as usize * 2];
        let mut parts_pcm = [[0i16; FRAME as usize * 2]; 3];
        // Time stamps are in units of 100 ns on the same clock as `start_qpc`.
        let start_100ns = (start_qpc as i128 * 10_000_000 / freq as i128) as i64;
        let to_pos = move |ts: i64| ((ts - start_100ns) as i128 * RATE as i128 / 10_000_000) as i64;
        // Packets can come this late and still be mixed.
        let margin = RATE * 150 / 1000;

        let cyc = || -> u64 {
            let mut c = 0u64;
            crate::recorder::QueryThreadCycleTime(windows::Win32::System::Threading::GetCurrentThread(), &mut c);
            c
        };
        let mut parts = [0u64; 4];
        let mut c_last = cyc();
        let mut mark = |i: usize| {
            let c = cyc();
            parts[i] += c - c_last;
            c_last = c;
        };
        while !sh.quit.load(Ordering::Relaxed) {
            // The thread wakes only 4 times per second. This loses nothing: the device buffer
            // holds 1 s of sound, each packet has a time stamp, and the mixer holds 1 s too.
            // The encoder is also faster with many frames in one run. A save ends the sleep (`wake`).
            std::thread::park_timeout(std::time::Duration::from_millis(250));
            mark(0);
            let now = qpc();
            let now_100ns = (now as i128 * 10_000_000 / freq as i128) as i64;
            // Is there a voice chat program? The search takes 1 ms, so it is rare. On a silent PC there is no search
            // and no pump. The separate tracks need sound in any case, to measure the time stamps.
            if heard && pump.is_none() && now >= search_at {
                search_at = now + freq * 10;
                heard = false;
                // Windows can separate programs only in the sound of all devices together. So this is not possible
                // when the user chose one device: the others must not be in the clip.
                pump = voice_program().filter(|p| desktop == Some("") && *p != refused).map(Pump::start);
            }
            if let Some(p) = &pump {
                let state = p.state.load(Ordering::Relaxed);
                if state == 1 && !apart && probe.is_none() {
                    probe = Some([0, 1, 2].map(|_| Lane::new(to_pos(now_100ns))));
                }
                let w = std::mem::take(&mut *p.waiting.lock().unwrap());
                let to = if apart { Some(&mut lanes) } else { probe.as_mut() };
                if let Some(to) = to {
                    for (voice, ts, n, at) in w.list {
                        to[voice as usize].packet(to_pos(ts) - late, n, at.map(|a| &w.pcm[a..a + n as usize * 2]), &sh);
                    }
                }
                if state == 2 {
                    if !apart {
                        refused = p.pid;
                    }
                    if apart {
                        lanes[0].follow();
                    }
                    (apart, pump, probe, late) = (false, None, None, 0);
                }
            }
            if moved.swap(false, Ordering::Relaxed) {
                sources.iter_mut().for_each(|s| s.0.check_at = 0);
            }
            let mut missing = 0;
            // One device after the other: first the desktop sound, then the microphone.
            let mut opening = sources.iter().any(|(s, lane)| s.pending.is_some() && !(apart && *lane == 0));
            for (s, lane) in sources.iter_mut() {
                if apart && *lane == 0 {
                    continue;
                }
                if let Some(rx) = s.pending.as_ref() {
                    match rx.try_recv() {
                        Ok(Ok(o)) => {
                            s.client = Some((o.0, o.1));
                            sh.devices.lock().unwrap()[(s.flow == eCapture) as usize].clone_from(&o.2);
                            s.dev_id = o.2;
                            s.pending = None;
                            sh.opens.fetch_add(1, Ordering::Relaxed);
                            // Only now: while the audio service hangs, a new list could hang too.
                            if let Some(l) = stale.then(|| Listen::new(&moved).ok()).flatten() {
                                (list, stale) = (l, false);
                                // A change since the last look had no message.
                                moved.store(true, Ordering::Relaxed);
                            }
                        }
                        Err(crate::queue::RecvError::Empty) => {}
                        _ => (s.pending, stale) = (None, true),
                    }
                    opening = s.pending.is_some();
                }
                // Follow a change of the default device: after a message, and each 10 s to be sure.
                // Each second while there is no device.
                mark(1);
                if now >= s.check_at && !opening {
                    s.check_at = now + if list.2 && s.client.is_some() { freq * 10 } else { freq };
                    let current = device(&list.0, s.flow, &s.want).map(|d| d.1).unwrap_or_default();
                    stale |= current.is_empty();
                    if s.client.is_none() || current != s.dev_id {
                        let (tx, rx) = crate::queue::channel();
                        let (flow, want) = (s.flow, s.want.clone());
                        crate::go(move || {
                            let r = open_device(flow, &want);
                            let id = r.as_ref().map(|o| o.2.clone()).map_err(|e| e.clone());
                            let _ = tx.send(r);
                            // Only now: the sound does not wait for the name.
                            note_device(flow, id);
                        });
                        s.pending = Some(rx);
                        opening = true;
                    }
                }
                mark(2);
                if s.poll(&mut lanes[*lane], probe.as_mut().filter(|_| *lane == 0).map(|p| &mut p[2]), &to_pos, now_100ns, &sh).is_err() {
                    // The device is gone (unplugged, asleep). The mixer continues with silence.
                    crate::log::note(if s.flow == eRender { "Desktop sound: the device is gone" } else { "Microphone: the device is gone" });
                    s.client = None;
                    s.check_at = 0;
                }
                if s.client.is_none() {
                    missing |= if s.flow == eCapture { 2 } else { 1 };
                }
            }
            sh.missing.store(missing, Ordering::Relaxed);
            sh.opening.store(opening, Ordering::Relaxed);
            mark(1);
            let now_pos = to_pos(now_100ns);
            // Half a second of both sources is there: compare them.
            if let Some(p) = &mut probe {
                const N: i64 = 26;
                if p[2].flushed + N * FRAME <= now_pos - margin {
                    let mut all = [0, 1, 2].map(|_| vec![0i16; (N * FRAME) as usize * 2]);
                    for (l, a) in p.iter_mut().zip(all.iter_mut()) {
                        for b in a.chunks_exact_mut(FRAME as usize * 2) {
                            l.take(b);
                        }
                    }
                    let [game, voice, device] = all;
                    let sum: Vec<i16> = game.iter().zip(&voice).map(|(a, b)| a.saturating_add(*b)).collect();
                    if let Some(l) = lag(&device, &sum) {
                        println!("voice chat gets its own track, time stamps {l} samples late");
                        crate::log::note(format!("Voice chat gets its own track, time stamps {l} samples late"));
                        // The test sound does not count.
                        println!("before the change: late {}, jumps {}", sh.late.swap(0, Ordering::Relaxed), sh.resyncs.swap(0, Ordering::Relaxed));
                        // From now on the pump has the sound of the game.
                        (late, apart, probe) = (l, true, None);
                        lanes[0].follow();
                        lanes[1].follow();
                        if let Some((s, _)) = sources.iter_mut().find(|s| s.1 == 0) {
                            if let Some((c, _)) = s.client.take() {
                                let _ = c.Stop();
                            }
                            // Open it at once when the voice chat program ends.
                            s.check_at = 0;
                        }
                    }
                }
            }
            // More than one source: the parts get their own rings and encoders.
            if (apart || (mic.is_some() && desktop.is_some())) && !split {
                split = true;
                let mut r = sh.rings.lock().unwrap();
                let parts = [r[0].twin(true), r[0].twin(false), r[0].twin(false)];
                r.extend(parts);
                // The encoders of the parts start with the next frame of the lanes.
                r[1..].iter_mut().for_each(|r| r.fill((lanes[0].flushed / FRAME) as u64));
            }
            while split && coders.len() < 3 {
                coders.push(Coder::new_quiet()?);
            }
            while lanes[0].flushed + FRAME <= now_pos - margin {
                let mut on = [0, 1, 2].map(|i| lanes[i].take(&mut parts_pcm[i]));
                if on[2] {
                    on[2] = mic_level(&mut parts_pcm[2], sh.mic_volume.load(Ordering::Relaxed));
                }
                // An open but silent player gives noise of 1 or 2. `lag` finds nothing in such sound.
                heard = heard || (on[0] && parts_pcm[0].iter().any(|x| x.unsigned_abs() > 8));
                if on.contains(&true) {
                    for (k, o) in pcm.iter_mut().enumerate() {
                        let sum: i32 = (0..3).filter(|i| on[*i]).map(|i| parts_pcm[i][k] as i32).sum();
                        *o = sum.clamp(-32768, 32767) as i16;
                    }
                }
                coder.frame(&mut pcm, on.contains(&true), &mut |f| sh.rings.lock().unwrap()[0].push(f))?;
                for (i, c) in coders.iter_mut().enumerate() {
                    c.frame(&mut parts_pcm[i], on[i], &mut |f| sh.rings.lock().unwrap()[i + 1].push(f))?;
                }
            }
            mark(3);
        }
        println!(
            "audio cycles, millions: sleep {} poll {} device check {} aac {}",
            parts[0] / 1_000_000,
            parts[1] / 1_000_000,
            parts[2] / 1_000_000,
            parts[3] / 1_000_000
        );
        for (s, _) in sources.iter() {
            if let Some((c, _)) = s.client.as_ref() {
                let _ = c.Stop();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use windows::Win32::Media::MediaFoundation::*;

    /// The log tells which call failed. On 2026-12-29 it had only the number.
    #[test]
    fn the_failed_call_is_named() {
        let t = no_device(&("Activate", windows::Win32::Foundation::E_INVALIDARG.into()));
        assert!(t.starts_with("no device works now: Activate: ") && t.contains("0x80070057"), "{t}");
    }

    /// A new list of devices takes the place of the old one, as after a time without sound. Opens no device.
    #[test]
    fn a_new_list_of_devices() {
        std::thread::spawn(|| unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let moved = Arc::new(AtomicBool::new(false));
            {
                let mut list = Listen::new(&moved).unwrap();
                let old = Arc::strong_count(&moved);
                for _ in 0..20 {
                    list = Listen::new(&moved).unwrap();
                }
                // The old ones get no messages, and nothing of them stays.
                assert_eq!(Arc::strong_count(&moved), old);
                drop(list);
            }
            assert_eq!(Arc::strong_count(&moved), 1);
            CoUninitialize();
        }).join().unwrap();
    }

    /// Opens the desktop sound for a moment. No microphone.
    #[test]
    #[ignore]
    fn a_new_process_hears() {
        assert_eq!((hears(Some(""), None), hears(None, None)), (1, 0));
    }

    /// Opens the sound of each output device for a moment. No microphone.
    #[test]
    #[ignore]
    fn each_output_opens() {
        for (id, name) in std::thread::spawn(|| unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            devices(false)
        }).join().unwrap() {
            let t = std::time::Instant::now();
            let want = id.clone();
            let r = std::thread::spawn(move || open_device(eRender, &want).map(|o| o.2)).join().unwrap();
            println!("{name}: {:?} after {} ms", r.as_ref().map(|i| *i == id), t.elapsed().as_millis());
        }
    }

    /// What the name of a device costs: of all devices, and of one.
    #[test]
    #[ignore]
    fn name_time() {
        std::thread::spawn(|| unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let (_, id) = device(&en, eRender, "").unwrap();
            for _ in 0..3 {
                let t = std::time::Instant::now();
                let n = devices(false).len();
                let all = t.elapsed();
                let t = std::time::Instant::now();
                let name = name_of(&en.GetDevice(&windows::core::HSTRING::from(&id)).unwrap()).unwrap();
                println!("{n} devices: {:.2} ms, {name}: {:.2} ms", all.as_secs_f64() * 1e3, t.elapsed().as_secs_f64() * 1e3);
            }
        }).join().unwrap();
    }

    pub fn adts(out: &mut Vec<u8>, f: &[u8]) {
        let len = f.len() + 7;
        out.extend_from_slice(&[
            0xff,
            0xf1,
            0x4c,
            0x80 | ((len >> 11) & 3) as u8,
            ((len >> 3) & 0xff) as u8,
            (((len & 7) << 5) | 0x1f) as u8,
            0xfc,
        ]);
        out.extend_from_slice(f);
    }

    /// The real pump with the voice chat program that runs now. This process plays noise that nobody can hear
    /// (8 of 32768). It must be in the game sound at the same place as in the sound of the device, and not in the voice.
    #[test]
    #[ignore]
    fn programs_apart() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Some(voice) = voice_program() else { return println!("no voice chat program runs") };
            let freq = frequency();
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let out: IAudioClient = default_device(&en, eRender).unwrap().0.Activate(CLSCTX_ALL, None).unwrap();
            out.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 60_000_000, 0, &FORMAT, None).unwrap();
            let r: IAudioRenderClient = out.GetService().unwrap();
            let n = 48000 * 5;
            let p = r.GetBuffer(n).unwrap() as *mut i16;
            let mut seed = 7u32;
            for i in 0..n as usize {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let x = if seed >> 20 & 1 == 1 { 8 } else { -8 };
                (*p.add(i * 2), *p.add(i * 2 + 1)) = (x, x);
            }
            r.ReleaseBuffer(n, 0).unwrap();
            let device = open_device_inner(eRender, "", &mut "").unwrap();
            let pump = Pump::start(voice);
            let start = (qpc() as i128 * 10_000_000 / freq as i128) as i64;
            let to_pos = |ts: i64| ((ts - start) as i128 * RATE as i128 / 10_000_000) as i64;
            let sh = AudioShared::new(10, Arc::new(AtomicU32::new(100)));
            // Game, voice, device.
            let mut all = [0; 3].map(|_| vec![0i16; RATE as usize * 2 * 5]);
            let mut lanes = [0; 3].map(|_| Lane::new(0));
            let mut pcm = [0i16; 2048];
            out.Start().unwrap();
            let mut most = 0;
            for _ in 0..16 {
                std::thread::sleep(std::time::Duration::from_millis(250));
                let now = (qpc() as i128 * 10_000_000 / freq as i128) as i64;
                let w = std::mem::take(&mut *pump.waiting.lock().unwrap());
                most = most.max(w.list.len());
                for (voice, ts, n, at) in w.list {
                    lanes[voice as usize].packet(to_pos(ts), n, at.map(|a| &w.pcm[a..a + n as usize * 2]), &sh);
                }
                let l = &mut lanes[2];
                packets(&device.1, now, &mut |ts, n, d| l.packet(to_pos(ts), n, d, &sh)).unwrap();
                while lanes[0].flushed + FRAME <= to_pos(now) - RATE * 150 / 1000 {
                    let at = lanes[0].flushed as usize * 2;
                    for (l, a) in lanes.iter_mut().zip(all.iter_mut()) {
                        if l.take(&mut pcm) {
                            a[at..at + 2048].copy_from_slice(&pcm);
                        }
                    }
                }
            }
            assert_eq!(pump.state.load(Ordering::Relaxed), 1);
            println!("jumps {}, late {}, up to {most} packets for each look", sh.resyncs.load(Ordering::Relaxed), sh.late.load(Ordering::Relaxed));
            let loud = |a: &Vec<i16>| (a.iter().map(|x| (*x as f32).powi(2)).sum::<f32>() / a.len() as f32).sqrt();
            println!("loudness: game {:.0}, voice {:.0}, device {:.0}", loud(&all[0]), loud(&all[1]), loud(&all[2]));
            let sum: Vec<i16> = all[0].iter().zip(&all[1]).map(|(a, b)| a.saturating_add(*b)).collect();
            for at in [0.5, 1.0, 1.5, 2.0, 2.5, 3.0] {
                let q = (at * 48000.0) as usize * 2..(at * 48000.0 + 24000.0) as usize * 2;
                let t = std::time::Instant::now();
                println!("at {at} s: {:?} samples late, {} ms of work", lag(&all[2][q.clone()], &sum[q]), t.elapsed().as_millis());
            }
        }
    }

    /// The complete audio thread for some seconds, with the same noise. Shows the parts and the cost.
    #[test]
    #[ignore]
    fn audio_thread() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let out: IAudioClient = default_device(&en, eRender).unwrap().0.Activate(CLSCTX_ALL, None).unwrap();
            out.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 100_000_000, 0, &FORMAT, None).unwrap();
            let r: IAudioRenderClient = out.GetService().unwrap();
            let n = 48000 * 9;
            let p = r.GetBuffer(n).unwrap() as *mut i16;
            let mut seed = 7u32;
            for i in 0..n as usize * 2 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *p.add(i) = if seed >> 20 & 1 == 1 { 8 } else { -8 };
            }
            r.ReleaseBuffer(n, 0).unwrap();
            out.Start().unwrap();
            let sh = AudioShared::new(20, Arc::new(AtomicU32::new(100)));
            let s2 = sh.clone();
            let t = std::thread::spawn(move || run(s2, qpc(), Some(""), None));
            std::thread::sleep(std::time::Duration::from_secs(9));
            sh.quit.store(true, Ordering::Relaxed);
            sh.wake();
            t.join().unwrap().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            for (name, r) in ["Mix", "Game", "Voice", "Microphone"].iter().zip(sh.rings.lock().unwrap().iter()) {
                let sound = r.frames.iter().filter(|f| f[..] != SILENT_FRAME).count();
                println!("{name}: {} frames, {sound} with sound, {} KB", r.frames.len(), r.bytes() / 1000);
            }
            println!("late {}, jumps {}", sh.late.load(Ordering::Relaxed), sh.resyncs.load(Ordering::Relaxed));
        }
    }

    /// The desktop sound opens, and the microphone after it. Opens the devices of this PC.
    #[test]
    #[ignore]
    fn one_device_after_the_other() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
        }
        let sh = AudioShared::new(20, Arc::new(AtomicU32::new(100)));
        let s2 = sh.clone();
        let t = std::thread::spawn(move || run(s2, qpc(), Some(""), Some("")));
        let (start, mut order) = (std::time::Instant::now(), vec![]);
        while sh.opens.load(Ordering::Relaxed) < 2 && start.elapsed().as_secs() < 30 {
            let m = sh.missing.load(Ordering::Relaxed);
            if order.last() != Some(&m) {
                order.push(m);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        println!("both devices after {} ms, away: {order:?}", start.elapsed().as_millis());
        std::thread::sleep(std::time::Duration::from_millis(600));
        assert_eq!((sh.opens.load(Ordering::Relaxed), sh.missing.load(Ordering::Relaxed), sh.opening.load(Ordering::Relaxed)), (2, 0, false));
        // For a moment only the microphone (2) is away, and never only the desktop sound (1).
        assert!(order.contains(&2) && !order.contains(&1), "{order:?}");
        sh.quit.store(true, Ordering::Relaxed);
        sh.wake();
        t.join().unwrap().unwrap();
    }

    #[test]
    fn microphone_loudness() {
        let run = |percent| {
            let mut v = [0, 1000, -1000, 30000, -32768];
            (mic_level(&mut v, percent), v)
        };
        assert_eq!(run(100), (true, [0, 1000, -1000, 30000, -32768]));
        assert_eq!(run(0), (false, [0; 5]));
        let (on, v) = run(200);
        assert!(on && (v[1] - 2000).abs() < 2 && (v[2] + 2000).abs() < 2 && v[3] > 32000 && v[4] < -32000, "{v:?}");
        assert!((run(50).1[1] - 500).abs() < 2);
    }

    /// The same sound with a known delay.
    #[test]
    fn finds_the_lag() {
        let mut seed = 5u32;
        let mut noise = |n: usize| -> Vec<i16> {
            (0..n).map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 19) as i16 - 4096
            }).collect()
        };
        let a = noise(60000);
        for l in [0i64, 1043, 1338, -700] {
            let q = |from: i64| a[from as usize * 2..(from as usize + 24000) * 2].to_vec();
            assert_eq!(lag(&q(3000), &q(3000 - l)), Some(l));
        }
        assert_eq!(lag(&a[..48000], &noise(48000)), None);
        assert_eq!(lag(&[0; 48000], &[0; 48000]), None);
        // Very soft sound (6 of 32768) still gives the right result. Only real silence is left out.
        let soft: Vec<i16> = a.iter().map(|x| if *x > 0 { 6 } else { -6 }).collect();
        assert_eq!(lag(&soft[6000..54000], &soft[6000 - 2086..54000 - 2086]), Some(1043));
        assert_eq!(lag(&a[..48000], &[0; 48000]), None);
    }

    /// Writes an AAC file with a click at exactly 1.0 s and at exactly 4.0 s, and silence between.
    /// `ffmpeg` then shows where the decoder puts the clicks. The difference to 1.0 s is the
    /// encoder delay (AAC_DELAY). The second click shows that the silence rule does not move the sound.
    #[test]
    fn aac_delay_file() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
        }
        let mut coder = Coder::new().unwrap();
        let mut out: Vec<u8> = Vec::new();
        let (mut frames, mut silent) = (0, 0);
        for block in 0..235 {
            let mut pcm = [0i16; 2048];
            let mut sound = false;
            for i in 0..1024 {
                let pos = block * 1024 + i;
                if (48000..48010).contains(&pos) || (192000..192010).contains(&pos) {
                    pcm[i * 2] = 30000;
                    pcm[i * 2 + 1] = 30000;
                    sound = true;
                }
            }
            coder
                .frame(&mut pcm, sound, &mut |f| {
                    frames += 1;
                    if f.len() == SILENT_FRAME.len() {
                        silent += 1;
                    }
                    adts(&mut out, &f);
                })
                .unwrap();
        }
        let path = std::env::temp_dir().join("openclip_aac_delay.aac");
        std::fs::write(&path, &out).unwrap();
        println!("235 blocks in, {frames} frames out, {silent} of them without encoder work, file {}", path.display());
    }

    /// The search before the change, for the comparison.
    fn toolhelp(names: &[&str]) -> Option<u32> {
        use windows::Win32::System::Diagnostics::ToolHelp::*;
        let mut found: Vec<(u32, u32)> = vec![];
        unsafe {
            let list = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(list, &mut e).is_ok();
            while more {
                let n = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
                let name = String::from_utf16_lossy(&e.szExeFile[..n]).to_lowercase();
                if names.contains(&name.as_str()) {
                    found.push((e.th32ProcessID, e.th32ParentProcessID));
                }
                more = Process32NextW(list, &mut e).is_ok();
            }
            let _ = windows::Win32::Foundation::CloseHandle(list);
        }
        found.iter().find(|p| !found.iter().any(|q| q.0 == p.1)).map(|p| p.0)
    }

    /// Both searches give the same process: programs with one process, with many, and with none.
    #[test]
    fn voice_search_is_right() {
        for n in ["explorer.exe", "svchost.exe", "lsass.exe", "dwm.exe", "cargo.exe", "msedge.exe", "no-such-program.exe"] {
            let (a, b) = (toolhelp(&[n]), first_of(&[n]));
            println!("{n}: {a:?}");
            assert_eq!(a, b, "{n}");
        }
        assert!(first_of(&["lsass.exe"]).is_some());
    }

    /// Measurement: CPU cycles and time for one search for a voice chat program.
    #[test]
    fn voice_search_speed() {
        let cyc = || unsafe {
            let mut c = 0u64;
            crate::recorder::QueryThreadCycleTime(windows::Win32::System::Threading::GetCurrentThread(), &mut c);
            c
        };
        for (name, f) in [("toolhelp", toolhelp as fn(&[&str]) -> Option<u32>), ("direct", first_of)].repeat(3) {
            let (c, t) = (cyc(), std::time::Instant::now());
            let mut found = None;
            for _ in 0..20 {
                found = f(&VOICE);
            }
            println!("{name}: {} thousand cycles, {:.2} ms per search, found {found:?}", (cyc() - c) / 20_000, t.elapsed().as_secs_f64() * 50.0);
        }
    }

    /// Measurement: the compare of two silent sources, as it runs while a voice chat program is open
    /// and there is no sound. It must give no result.
    #[test]
    fn silent_compare_speed() {
        const N: usize = 26 * FRAME as usize;
        let cyc = || unsafe {
            let mut c = 0u64;
            crate::recorder::QueryThreadCycleTime(windows::Win32::System::Threading::GetCurrentThread(), &mut c);
            c
        };
        for _ in 0..3 {
            let c = cyc();
            for _ in 0..20 {
                let v = vec![0i16; N * 2];
                assert_eq!(lag(std::hint::black_box(&v), std::hint::black_box(&v)), None);
            }
            println!("compare of {} ms of silence: {} thousand cycles", N * 1000 / RATE as usize, (cyc() - c) / 20_000);
        }
    }

    /// Measurement: CPU cycles for one AAC frame of music-like sound, in one run and with pauses.
    #[test]
    fn aac_speed() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
        }
        let cyc = || unsafe {
            let mut c = 0u64;
            crate::recorder::QueryThreadCycleTime(windows::Win32::System::Threading::GetCurrentThread(), &mut c);
            c
        };
        let mut aac = Aac::new(AAC_BITRATE).unwrap();
        let mut seed = 12345u32;
        let mut phase = 0f32;
        let mut make = |pcm: &mut [i16]| {
            for i in 0..1024 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                phase += 0.05;
                let v = (phase.sin() * 8000.0 + (phase * 3.7).sin() * 4000.0) as i32 + ((seed >> 20) as i32 - 2048);
                pcm[i * 2] = v as i16;
                pcm[i * 2 + 1] = (v / 2) as i16;
            }
        };
        let mut pcm = [0i16; 2048];
        for pause in [0u64, 20, 250] {
            let per = if pause == 250 { 12 } else { 1 };
            let (mut total, mut frames) = (0u64, 0u64);
            for _ in 0..(if pause == 0 { 500 } else if pause == 20 { 150 } else { 12 }) {
                if pause > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(pause));
                }
                for _ in 0..per {
                    make(&mut pcm);
                    let c = cyc();
                    aac.encode(&pcm, &mut |_| {}).unwrap();
                    total += cyc() - c;
                    frames += 1;
                }
            }
            println!("pause {pause} ms, {per} frames per wake: {} thousand cycles per frame", total / frames / 1000);
        }
    }
}
