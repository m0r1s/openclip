//! Audio: desktop sound (WASAPI loopback) and optional microphone,
//! mixed to one 48 kHz stereo stream and encoded to AAC.
//!
//! There are also separate tracks. Automatic: the game, the voice chat, all other sounds and the microphone.
//! By hand: each program that the user chose, and the microphone.
//!
//! Sync rule: the audio stream is a line of samples that starts at the same
//! moment as video frame 0. Each captured packet has a time stamp. The mixer
//! puts the packet at the sample position of that time. Positions without
//! a packet stay silent. Thus silence gaps and lost devices cannot shift the sound.

use crate::aac::Aac;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicIsize, AtomicU32, Ordering};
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

/// So many programs can have their own track by hand.
pub const PROGRAMS: usize = 4;
/// The most separate tracks in a clip: these programs and the microphone.
pub const PARTS: usize = PROGRAMS + 1;
/// The names of the tracks in clips and recordings up to version 0.3.0.
pub const OLD_NAMES: [&str; 3] = ["Game", "Voice", "Microphone"];
/// The automatic tracks.
const GAME: usize = 0;
const CHAT: usize = 1;
const OTHER: usize = 2;
const NAMES: [&str; 3] = ["Game", "Voice chat", "Other sounds"];

/// Which sound goes into the clips.
#[derive(Clone, Default, PartialEq)]
pub struct Wish {
    /// The id of the sound device, empty = the default one. None = no sound of the PC.
    pub desktop: Option<String>,
    /// Only the sound of these programs: the name of the file, and the name for people. Empty = automatic.
    pub programs: Vec<(String, String)>,
    /// The id of the microphone, empty = the default one. None = no microphone.
    pub mic: Option<String>,
}

impl Wish {
    fn by_hand(&self) -> bool {
        self.desktop.is_some() && !self.programs.is_empty()
    }
    /// The names of the tracks. The microphone is the last one.
    fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = match self.desktop {
            None => vec![],
            _ if self.by_hand() => self.programs.iter().take(PROGRAMS).map(|p| p.1.clone()).collect(),
            _ => NAMES.map(String::from).to_vec(),
        };
        v.extend(self.mic.iter().map(|_| "Microphone".to_string()));
        v
    }
}

/// The names for the tracks of one clip. `loud`: which ones have sound in it.
/// Without a game and a voice chat, "other sounds" would be a strange name for all of them.
pub fn labels(names: &[String], loud: &[bool]) -> Vec<String> {
    let mut v = names.to_vec();
    if names.len() >= 3 && names[..3] == NAMES && !loud[GAME] && !loud[CHAT] {
        v[OTHER] = "Desktop sound".into();
    }
    v
}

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
    /// The names of the separate tracks, and the one that has all sound of the PC before there are separate tracks.
    pub names: Vec<String>,
    pub first: usize,
    /// The window of the game, 0 = no game runs.
    pub game: AtomicIsize,
}

impl AudioShared {
    pub fn new(seconds: u32, mic_volume: Arc<AtomicU32>, wish: &Wish) -> Arc<Self> {
        Arc::new(AudioShared {
            names: wish.names(),
            first: if wish.desktop.is_some() && !wish.by_hand() { OTHER } else { 0 },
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
    /// So much of the sound before `flushed` stays, for the subtraction.
    const KEEP: i64 = 3 * FRAME;

    fn new(flushed: i64) -> Self {
        Lane { buf: vec![0; RATE as usize * 2], sound_end: 0, flushed, next: i64::MIN / 2, floor: 0 }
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

    /// The same for a source that knows the exact place of each packet.
    fn put(&mut self, at: i64, frames: i64, data: Option<&[i16]>, sh: &AudioShared) {
        if at != self.next {
            self.next = at;
            sh.resyncs.fetch_add(1, Ordering::Relaxed);
        }
        self.packet(at, frames, data, sh);
    }

    fn add(&mut self, pos: i64, data: &[i16]) -> bool {
        let mut all = true;
        for (i, s) in data.chunks_exact(2).enumerate() {
            let p = pos + i as i64;
            if p < self.floor {
                continue;
            }
            if p < self.flushed || p >= self.flushed + RATE - Self::KEEP {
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
    /// Both channels of one sample, from `KEEP` before `flushed` on.
    fn sample(&self, p: i64) -> [i16; 2] {
        let i = p.rem_euclid(RATE) as usize * 2;
        [self.buf[i], self.buf[i + 1]]
    }
    /// Take the next frame. Returns false when the frame is silence (`out` is not written then).
    fn take(&mut self, out: &mut [i16]) -> bool {
        // All is zero here already. After hours of sleep of the PC there are a million of these frames.
        if self.sound_end <= self.flushed - Self::KEEP {
            self.flushed += FRAME;
            return false;
        }
        for p in self.flushed - Self::KEEP..self.flushed - Self::KEEP + FRAME {
            let i = p.rem_euclid(RATE) as usize * 2;
            self.buf[i..i + 2].fill(0);
        }
        let sound = self.sound_end > self.flushed;
        if sound {
            (self.flushed..).zip(out.chunks_exact_mut(2)).for_each(|(p, o)| o.copy_from_slice(&self.sample(p)));
        }
        self.flushed += FRAME;
        sound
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
pub fn hears(wish: &Wish) -> u32 {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let works = |flow, want: Option<&str>| want.map_or(false, |w| open_device(flow, w).is_ok()) as u32;
    // For chosen programs no device opens.
    works(eRender, wish.desktop.as_deref().filter(|_| !wish.by_hand())) | works(eCapture, wish.mic.as_deref()) << 1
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

/// Programs that make virtual sound devices. They play the sound of all others again, so everything would be there twice.
const MIXERS: [&str; 9] = ["steelseriessonar.exe", "wavelink.exe", "elgato.wavelink.exe", "voicemeeter.exe", "voicemeeter_x64.exe", "voicemeeterpro.exe", "voicemeeterpro_x64.exe", "voicemeeter8.exe", "voicemeeter8x64.exe"];

/// One process that runs now.
struct Process {
    pid: u32,
    parent: u32,
    /// When it started.
    born: i64,
    /// The place of its name in the list that was asked for.
    name: Option<usize>,
}

/// The first process of a program. The others are its children.
fn root(list: &[Process], is: &dyn Fn(usize) -> bool) -> Option<u32> {
    let mine = |p: &&Process| p.name.is_some_and(is);
    list.iter().filter(mine).find(|p| !list.iter().filter(mine).any(|q| q.pid == p.parent)).map(|p| p.pid)
}

/// Did `above` start this process, or one of the processes over it?
fn inside(list: &[Process], pid: u32, above: u32) -> bool {
    let mut at = list.iter().find(|p| p.pid == pid);
    for _ in 0..32 {
        // Windows uses the number of an ended process again. A parent is always older.
        let Some(up) = at.and_then(|c| list.iter().find(|p| p.pid == c.parent && p.pid != c.pid && p.born <= c.born)) else { return false };
        if up.pid == above {
            return true;
        }
        at = Some(up);
    }
    false
}

/// The voice chat program that runs.
pub fn chat() -> Option<u32> {
    root(&processes(&VOICE), &|_| true)
}

/// All processes. One call to Windows and no text conversion: the recorder does this for its whole life.
/// The documented way (Toolhelp) makes a copy of the list first.
fn processes(names: &[&str]) -> Vec<Process> {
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
            return vec![];
        }
        buf = Vec::with_capacity(need as usize / 8 + 4096);
    }
    let names: Vec<Vec<u16>> = names.iter().map(|n| n.encode_utf16().collect()).collect();
    let low = |x: u16| if (65..=90).contains(&x) { x + 32 } else { x };
    let same = |a: &[u16], b: &[u16]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| low(*x) == low(*y));
    let mut found = Vec::with_capacity(400);
    let mut at = buf.as_ptr() as *const u8;
    loop {
        // Windows aligns each entry to 8 bytes.
        let e = unsafe { &*(at as *const Entry) };
        if !e.name.is_null() {
            let name = unsafe { std::slice::from_raw_parts(e.name, e.name_bytes as usize / 2) };
            found.push(Process { pid: e.pid as u32, parent: e.parent as u32, born: e.times[3], name: names.iter().position(|v| same(name, v)) });
        }
        if e.next == 0 {
            break;
        }
        at = unsafe { at.add(e.next as usize) };
    }
    found
}

/// One stream of sound: a program with all processes that it started (`only`), or all sound without them.
#[derive(Clone, PartialEq, Debug)]
struct Take {
    /// The track that gets this sound.
    track: usize,
    pid: u32,
    only: bool,
    /// Tracks whose sound is in this stream too. It goes out again.
    minus: Vec<usize>,
}

/// Automatic: the game, the voice chat, and all other sounds. Empty: neither of the two runs.
/// Windows cannot leave out two programs in one stream. So the last stream leaves out one, and the rest is taken away.
fn automatic(list: &[Process], game: u32, bad: &dyn Fn(u32) -> bool) -> Vec<Take> {
    let chat = root(list, &|n| n < VOICE.len()).filter(|p| !bad(*p));
    let game = Some(game).filter(|g| *g != 0 && Some(*g) != chat && !bad(*g) && list.iter().any(|p| p.pid == *g));
    let Some(first) = chat.or(game) else { return vec![] };
    let mut v: Vec<Take> = [(GAME, game), (CHAT, chat)].into_iter().filter_map(|(track, p)| p.map(|pid| Take { track, pid, only: true, minus: vec![] })).collect();
    nested(list, &mut v);
    // A mixer plays all sound again, so that one stays out.
    let out = root(list, &|n| n >= VOICE.len()).filter(|p| !bad(*p)).unwrap_or(first);
    let within = |a: u32, b: u32| a == b || inside(list, a, b);
    let minus = v.iter().filter(|t| !within(t.pid, out) && !v.iter().any(|u| inside(list, t.pid, u.pid))).map(|t| t.track).collect();
    v.push(Take { track: OTHER, pid: out, only: false, minus });
    v
}

/// A program that another one started is in the sound of that one too, for example a game in the sound of its launcher.
fn nested(list: &[Process], v: &mut [Take]) {
    for i in 0..v.len() {
        let mine: Vec<(usize, u32)> = v.iter().filter(|t| inside(list, t.pid, v[i].pid)).map(|t| (t.track, t.pid)).collect();
        v[i].minus = mine.iter().filter(|a| !mine.iter().any(|b| inside(list, a.1, b.1))).map(|a| a.0).collect();
    }
}

/// By hand: each chosen program that runs.
fn chosen(list: &[Process], count: usize, bad: &dyn Fn(u32) -> bool) -> Vec<Take> {
    let mut v: Vec<Take> = (0..count).filter_map(|i| root(list, &|n| n == i).filter(|p| !bad(*p)).map(|pid| Take { track: i, pid, only: true, minus: vec![] })).collect();
    nested(list, &mut v);
    v
}

impl Source {
    fn new(flow: EDataFlow, want: &str) -> Self {
        Source { flow, want: want.into(), client: None, dev_id: String::new(), check_at: 0, pending: None }
    }

    /// Move all waiting packets to the lane. `to_pos` converts a time stamp to a sample position.
    unsafe fn poll(&mut self, lane: &mut Lane, to_pos: &dyn Fn(i64) -> i64, now_100ns: i64, sh: &AudioShared) -> Result<()> {
        let Some((_, cap)) = self.client.as_ref() else { return Ok(()) };
        packets(cap, now_100ns, &mut |ts, frames, data| lane.packet(to_pos(ts), frames, data, sh))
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

/// What the pump gives to the audio thread.
enum Got {
    /// The track, the place, the number of samples, and the place in `pcm` or None for silence.
    Sound(usize, i64, i64, Option<usize>),
    /// From this place on, the streams are other ones.
    Plan(i64, Vec<Take>),
}

#[derive(Default)]
struct Waiting {
    list: Vec<Got>,
    pcm: Vec<i16>,
}

/// How many samples `late` is behind `sound`, from -50 to 50 ms. Both are stereo with the same length.
/// None when it is too quiet or not clear.
fn lag(sound: &[i16], late: &[i16]) -> Option<i64> {
    best_lag(sound, late).filter(|l| l.1 > 0.9).map(|l| l.0)
}

/// `lag` searches so many samples in both directions: 50 ms.
const MOST: usize = 2400;
/// The exact search at the end goes a little farther.
const FAR: usize = MOST + 12;

fn mono(v: &[i16]) -> Vec<f32> {
    v.chunks_exact(2).map(|s| s[0] as f32 + s[1] as f32).collect()
}

/// How equal are they, when `b` moves by `lag`? `most` samples at both ends of `a` are left out.
fn equal(a: &[f32], b: &[f32], most: usize, lag: i64) -> f32 {
    let x = &a[most..a.len() - most];
    let y = &b[(most as i64 + lag) as usize..][..x.len()];
    // Eight samples in one step. The release build is made for a small size, so the compiler does not do this itself.
    use std::arch::x86_64::*;
    let mut sums = [[0f32; 4]; 3];
    unsafe {
        let mut s = [_mm_setzero_ps(); 6];
        for (x, y) in x.chunks_exact(8).zip(y.chunks_exact(8)) {
            for half in 0..2 {
                let (x, y) = (_mm_loadu_ps(x.as_ptr().add(half * 4)), _mm_loadu_ps(y.as_ptr().add(half * 4)));
                s[half] = _mm_add_ps(s[half], _mm_mul_ps(x, y));
                s[half + 2] = _mm_add_ps(s[half + 2], _mm_mul_ps(x, x));
                s[half + 4] = _mm_add_ps(s[half + 4], _mm_mul_ps(y, y));
            }
        }
        for (i, sum) in sums.iter_mut().enumerate() {
            _mm_storeu_ps(sum.as_mut_ptr(), _mm_add_ps(s[i * 2], s[i * 2 + 1]));
        }
    }
    let [xy, xx, yy] = sums.map(|s| s.iter().sum::<f32>());
    if xx.min(yy) / (x.len() as f32) < 4.0 { 0.0 } else { xy / (xx * yy).sqrt() }
}

/// The best place, and how equal the two are there (1 = the same sound).
fn best_lag(sound: &[i16], late: &[i16]) -> Option<(i64, f32)> {
    const STEP: usize = 8;
    let n = sound.len().min(late.len()) / 2;
    if n < MOST * 4 {
        return None;
    }
    // Silence has no match. A voice chat program can be open for hours without a sound, so this must be cheap.
    // The limit is the one of `equal` below: with less energy in all samples, no part can have more.
    let quiet = |v: &[i16]| {
        let e: i64 = v[..n * 2].chunks_exact(2).map(|s| (s[0] as i64 + s[1] as i64).pow(2)).sum();
        e < 4 * (n - 2 * FAR) as i64
    };
    if quiet(sound) || quiet(late) {
        return None;
    }
    let (a, b) = (mono(sound), mono(late));
    let best = |v: &mut dyn Iterator<Item = (i64, f32)>| v.max_by(|x, y| x.1.total_cmp(&y.1));
    // First with 1/8 of the samples, then exactly.
    let few = |v: &[f32]| v[..n].chunks_exact(STEP).map(|c| c.iter().sum::<f32>() / STEP as f32).collect::<Vec<_>>();
    let (fa, fb) = (few(&a), few(&b));
    let most = (MOST / STEP) as i64;
    let near = best(&mut (-most..=most).map(|l| (l, equal(&fa, &fb, most as usize, l))))?.0 * STEP as i64;
    best(&mut (near - 12..=near + 12).map(|l| (l, equal(&a[..n], &b[..n], FAR, l))))
}

/// Takes the sound of single programs. Windows keeps only 30 ms of this sound (measured, no setting changes it).
/// Thus a small thread gets it often, and the audio thread can sleep as before.
#[derive(Default)]
struct Pump {
    /// The streams that the audio thread wants. The ones that are there already go on without a gap:
    /// Windows does not give the same stream two times (test `the_same_stream_twice`).
    want: Mutex<Vec<Take>>,
    waiting: Mutex<Waiting>,
    /// Tracks that must move: the track, and by how many samples.
    moves: Mutex<Vec<(usize, i64)>>,
    quit: AtomicBool,
    /// 0 = it starts, 1 = it works, 2 = it does not work.
    state: AtomicU32,
    /// The time stamp of place 0, in 100 ns.
    zero: AtomicI64,
    /// One of the programs ended. All other sound goes on.
    gone: AtomicBool,
    /// A program whose sound Windows does not give. The other streams go on.
    failed: AtomicU32,
}

/// The one who holds it wants the sound. When it is dropped, the thread ends.
struct Holder(Arc<Pump>);

impl std::ops::Deref for Holder {
    type Target = Pump;
    fn deref(&self) -> &Pump {
        &self.0
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
    }
}

/// The time stamps of one stream. Each packet has 10 ms, and the packets of all streams lie on one grid:
/// sound that is in two streams is at exactly the same place in both (test `rest_is_clean`).
/// The time stamps themselves are up to 5 ms off, so they only say which place of the grid is the right one.
#[derive(Default)]
struct Grid {
    /// Samples so far.
    count: i64,
    /// Time stamps of sample 0, one from each of the first packets. Then the one in the middle.
    first: Vec<f64>,
    zero: f64,
    /// The place of sample 0.
    shift: i64,
    /// How far the time stamps are away now, in samples.
    off: f64,
}

impl Grid {
    const PACKET: f64 = PACKET as f64;
    const FIRST: usize = 16;

    fn learn(&mut self, ts: i64, n: i64) {
        self.first.push(ts as f64 - self.count as f64 * 1e7 / RATE as f64);
        self.count += n;
    }
    fn knows(&self) -> bool {
        self.first.len() >= Self::FIRST
    }
    /// `base` is the time stamp of place 0.
    fn start(&mut self, base: Option<f64>) -> f64 {
        self.first.sort_by(f64::total_cmp);
        self.zero = self.first[self.first.len() / 2];
        let base = base.unwrap_or(self.zero);
        self.shift = (((self.zero - base) * RATE as f64 / 1e7 / Self::PACKET).round() * Self::PACKET) as i64;
        base
    }
    fn next(&self) -> i64 {
        self.count + self.shift
    }
    /// The place of this packet.
    fn place(&mut self, ts: i64, n: i64) -> i64 {
        let mut e = (ts as f64 - self.zero) * RATE as f64 / 1e7 - self.count as f64;
        // A hole of more than one packet is clear at once.
        if e.abs() > Self::PACKET * 1.5 {
            let by = ((e / Self::PACKET).round() * Self::PACKET) as i64;
            (self.count, self.off) = (self.count + by, 0.0);
            e -= by as f64;
        }
        self.off += (e - self.off) / 4.0;
        // One packet is missing, or the two clocks went apart. All streams move by whole packets.
        if self.off.abs() > 300.0 {
            let by = ((self.off / Self::PACKET).round() * Self::PACKET) as i64;
            self.count += by;
            self.off -= by as f64;
        }
        self.count += n;
        self.count - n + self.shift
    }
}

/// One stream of the pump.
struct Stream {
    pid: u32,
    only: bool,
    open: Opened,
    grid: Grid,
    /// It gives no sound before this place.
    from: i64,
    /// Windows signals it when the program ends.
    end: Option<windows::core::Owned<windows::Win32::Foundation::HANDLE>>,
}

/// The next plan, until its new streams are ready.
struct Coming {
    plan: Vec<Take>,
    /// The streams from the helper thread, or the program that gives none.
    opens: Option<crate::queue::Receiver<std::result::Result<Vec<(u32, bool, Opened)>, u32>>>,
    new: Vec<Stream>,
    turns: u32,
}

impl Pump {
    /// Less than half of what Windows keeps.
    const EVERY_MS: i64 = 14;
    /// The time stamps are 500 to 1440 samples late, different at each start. This is the middle, for when it
    /// cannot be measured. The sound is then at most 10 ms wrong, less than one picture.
    const LATE: i64 = 1000;

    fn start(plan: Vec<Take>) -> Holder {
        let me = Arc::new(Pump { want: Mutex::new(plan), ..Default::default() });
        let p = me.clone();
        crate::go(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if let Err(e) = p.run() {
                println!("sound of a program: {e}");
                crate::log::note(format!("No separate sound of the programs: {e}"));
            }
            p.state.store(2, Ordering::Relaxed);
            CoUninitialize();
        });
        Holder(me)
    }

    unsafe fn run(&self) -> Result<()> {
        use windows::core::Owned;
        use windows::Win32::System::Threading::*;
        let timer = Owned::new(CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)?);
        // It works some microseconds each time. When it comes late because of a game, sound is lost.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        let freq = frequency();
        let (mut plan, mut streams): (Vec<Take>, Vec<Stream>) = (vec![], vec![]);
        let mut coming: Option<Coming> = None;
        while !self.quit.load(Ordering::Relaxed) {
            SetWaitableTimer(*timer, &(-Self::EVERY_MS * 10_000), 0, None, None, false)?;
            // The wait also ends when a program ends. One that protects itself gives no handle, then the next search finds it.
            let ends: Vec<_> = streams.iter().filter_map(|s| s.end.as_ref()).map(|h| **h).chain([*timer]).collect();
            let r = WaitForMultipleObjects(&ends, false, INFINITE).0 as usize;
            if r + 1 < ends.len() {
                streams.iter_mut().filter(|s| s.end.as_ref().is_some_and(|h| **h == ends[r])).for_each(|s| s.end = None);
                self.gone.store(true, Ordering::Relaxed);
            }
            let now = (qpc() as i128 * 10_000_000 / freq as i128) as i64;
            for (track, by) in self.moves.lock().unwrap().drain(..) {
                plan.iter().zip(&mut streams).filter(|s| s.0.track == track).for_each(|s| s.1.grid.shift += by);
            }
            {
                let mut w = self.waiting.lock().unwrap();
                // Nobody takes it: the audio thread hangs.
                if w.pcm.len() > RATE as usize * 4 * streams.len().max(1) {
                    w.pcm.clear();
                    w.list.retain(|g| matches!(g, Got::Plan(..)));
                }
                for (t, s) in plan.iter().zip(&mut streams) {
                    let (grid, from) = (&mut s.grid, s.from);
                    packets(&s.open.1, now, &mut |ts, n, data| {
                        let place = grid.place(ts, n);
                        if place < from {
                            return;
                        }
                        // Windows adds noise of 1 of 32768 to silence. Silence must cost nothing.
                        let at = data.filter(|d| d.iter().any(|x| x.unsigned_abs() > 1)).map(|d| {
                            w.pcm.extend_from_slice(d);
                            w.pcm.len() - d.len()
                        });
                        w.list.push(Got::Sound(t.track, place, n, at));
                    })?;
                }
            }
            let c = match &mut coming {
                Some(c) => c,
                None => {
                    let want = self.want.lock().unwrap().clone();
                    if want == plan {
                        continue;
                    }
                    let new: Vec<(u32, bool)> = want.iter().map(|t| (t.pid, t.only)).filter(|n| !streams.iter().any(|s| (s.pid, s.only) == *n)).collect();
                    // Windows can need long for it, and the other streams must not wait.
                    let (tx, rx) = crate::queue::channel();
                    crate::go(move || {
                        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                        let _ = tx.send(new.into_iter().map(|(pid, only)| open_program(pid, only).map(|o| (pid, only, o)).map_err(|_| pid)).collect());
                        CoUninitialize();
                    });
                    coming.insert(Coming { plan: want, opens: Some(rx), new: vec![], turns: 0 })
                }
            };
            let mut failed = None;
            if let Some(rx) = &c.opens {
                match rx.try_recv() {
                    Ok(Ok(v)) => {
                        c.new = v.into_iter().map(|(pid, only, open)| {
                            let end = only.then(|| OpenProcess(PROCESS_SYNCHRONIZE, false, pid).ok()).flatten().map(|h| Owned::new(h));
                            Stream { pid, only, open, grid: Grid::default(), from: 0, end }
                        }).collect();
                        c.opens = None;
                    }
                    Ok(Err(pid)) => failed = Some(pid),
                    Err(crate::queue::RecvError::Empty) => continue,
                    _ => return Err(AUDCLNT_E_SERVICE_NOT_RUNNING.into()),
                }
            }
            for s in &mut c.new {
                // The first streams waited for the last one and lost sound, so the count starts with the second turn.
                packets(&s.open.1, now, &mut |ts, n, _| if c.turns > 0 { s.grid.learn(ts, n) })?;
            }
            c.turns += 1;
            if c.turns > 200 {
                failed = c.new.iter().find(|s| !s.grid.knows()).map(|s| s.pid);
            }
            if let Some(pid) = failed {
                self.failed.store(pid, Ordering::Relaxed);
                if streams.is_empty() {
                    return Err(AUDCLNT_E_SERVICE_NOT_RUNNING.into());
                }
                crate::log::note("Windows does not give the sound of one program");
                self.want.lock().unwrap().clone_from(&plan);
                coming = None;
                continue;
            }
            if !c.new.iter().all(|s| s.grid.knows()) {
                continue;
            }
            // All are ready: the change to the new plan.
            let mut c = coming.take().unwrap();
            let base = (!streams.is_empty()).then(|| self.zero.load(Ordering::Relaxed) as f64);
            c.new.iter_mut().fold(base, |b, s| Some(s.grid.start(b))).inspect(|b| self.zero.store(*b as i64, Ordering::Relaxed));
            let at = streams.iter().chain(&c.new).map(|s| s.grid.next()).max().unwrap_or(0);
            c.new.iter_mut().for_each(|s| s.from = at);
            streams.append(&mut c.new);
            plan = c.plan;
            // In the order of the plan. Each stream is in it one time.
            let mut old = std::mem::take(&mut streams);
            for t in &plan {
                if let Some(i) = old.iter().position(|s| (s.pid, s.only) == (t.pid, t.only)) {
                    streams.push(old.swap_remove(i));
                }
            }
            old.iter().for_each(|s| drop(s.open.0.Stop()));
            self.waiting.lock().unwrap().list.push(Got::Plan(at, plan.clone()));
            self.state.store(1, Ordering::Relaxed);
        }
        streams.iter().for_each(|s| drop(s.open.0.Stop()));
        let mut c = 0u64;
        crate::recorder::QueryThreadCycleTime(GetCurrentThread(), &mut c);
        println!("pump: {} million cycles", c / 1_000_000);
        Ok(())
    }
}

type Pcm = [i16; FRAME as usize * 2];

/// All packets of a program's sound have 10 ms.
const PACKET: i64 = RATE / 100;

/// The sound that waits for the encoder: one lane for each track.
struct Desk {
    lanes: Vec<Lane>,
    /// The sound of the speakers. It is the track "Other sounds" while no pump runs, and it fills the holes of the pump.
    speakers: Lane,
    /// So many of them are sound of the PC. The microphone comes after them.
    count: usize,
    /// Which streams the lanes have, and from which place on. No streams: the sound of the speakers.
    plans: VecDeque<(i64, Vec<Take>)>,
    /// How many packets track `m` moves before it is taken out of track `t`: `packets[t][m]`.
    packets: [[i64; PARTS]; PARTS],
    /// The last frame before the subtraction, and which tracks had sound.
    raw: ([Pcm; PARTS], [bool; PARTS]),
    /// The last frame of all sound of the PC, or None for silence. No subtraction is in it.
    mix: Option<Pcm>,
}

impl Desk {
    fn new(tracks: usize, count: usize, flushed: i64) -> Self {
        Desk { lanes: (0..tracks).map(|_| Lane::new(flushed)).collect(), speakers: Lane::new(flushed), count, plans: VecDeque::from([(i64::MIN, vec![])]), packets: Default::default(), raw: ([[0; FRAME as usize * 2]; PARTS], [false; PARTS]), mix: None }
    }
    fn flushed(&self) -> i64 {
        self.lanes[0].flushed
    }

    /// Move all that waits in the pump to the lanes. `late` = how late the time stamps are, in samples.
    fn pour(&mut self, pump: &Pump, late: i64, to_pos: &dyn Fn(i64) -> i64, sh: &AudioShared) {
        let zero = to_pos(pump.zero.load(Ordering::Relaxed)) - late;
        let w = std::mem::take(&mut *pump.waiting.lock().unwrap());
        for g in w.list {
            match g {
                Got::Sound(track, place, n, at) => self.lanes[track].put(zero + place, n, at.map(|a| &w.pcm[a..a + n as usize * 2]), sh),
                Got::Plan(place, plan) => self.plans.push_back((zero + place, plan)),
            }
        }
    }

    /// The next frame of all tracks. True = the track has sound.
    fn frame(&mut self, out: &mut [Pcm; PARTS]) -> [bool; PARTS] {
        let at = self.flushed();
        while self.plans.get(1).is_some_and(|p| p.0 <= at) {
            self.plans.pop_front();
        }
        let mut on = [false; PARTS];
        out.iter_mut().for_each(|o| o.fill(0));
        for (i, l) in self.lanes.iter_mut().enumerate() {
            on[i] = l.take(&mut out[i]);
        }
        let mut speakers = [0; FRAME as usize * 2];
        let loud = self.speakers.take(&mut speakers);
        self.raw = (*out, on);
        let mut mix = [0i16; FRAME as usize * 2];
        for k in 0..self.plans.len() {
            let end = self.plans.get(k + 1).map_or(i64::MAX, |p| p.0);
            let (from, to) = (self.plans[k].0.clamp(at, at + FRAME), end.clamp(at, at + FRAME));
            if from == to {
                continue;
            }
            let part = (from - at) as usize * 2..(to - at) as usize * 2;
            if self.plans[k].1.is_empty() {
                if loud {
                    out[OTHER][part.clone()].copy_from_slice(&speakers[part.clone()]);
                    mix[part.clone()].copy_from_slice(&speakers[part]);
                    on[OTHER] = true;
                }
                continue;
            }
            let minus: Vec<(usize, usize)> = self.plans[k].1.iter().flat_map(|t| t.minus.iter().map(|m| (t.track, *m))).collect();
            // What is in another stream is in the mix already.
            for i in (0..self.count).filter(|i| self.raw.1[*i] && !minus.iter().any(|m| m.1 == *i)) {
                mix[part.clone()].iter_mut().zip(&self.raw.0[i][part.clone()]).for_each(|(o, x)| *o = o.saturating_add(*x));
            }
            if loud {
                fill(&mut mix[part.clone()], &speakers[part.clone()]);
            }
            for &(t, m) in &minus {
                if !self.raw.1[t] || self.lanes[m].sound_end <= at - Lane::KEEP {
                    continue;
                }
                self.packets[t][m] = self.place(at, t, m);
                let by = self.packets[t][m] * PACKET;
                for (p, o) in (from..to).zip(out[t][part.clone()].chunks_exact_mut(2)) {
                    let x = self.lanes[m].sample(p - by);
                    (o[0], o[1]) = (o[0].saturating_sub(x[0]), o[1].saturating_sub(x[1]));
                }
                // What stays of silence is noise of 1 or 2.
                on[t] = out[t].iter().any(|x| x.unsigned_abs() > 2);
                // The mix has the sound of `m` where `t` has it. Put it there in its own track too.
                if by != 0 && !minus.iter().any(|x| x.0 == m || x.1 == t) {
                    for (p, o) in (from..to).zip(out[m][part.clone()].chunks_exact_mut(2)) {
                        o.copy_from_slice(&self.lanes[m].sample(p - by));
                    }
                    on[m] = out[m].iter().any(|x| *x != 0);
                }
            }
        }
        self.mix = (loud || self.raw.1[..self.count].contains(&true)).then_some(mix);
        on
    }

    /// Where is the sound of track `m` in track `t`, in packets? Each time a program starts or stops its sound, Windows
    /// drops some packets of all streams, not the same number in each. The time stamps do not tell it exactly,
    /// but the sound does: at the right place, the subtraction leaves the least.
    fn place(&self, at: i64, t: usize, m: usize) -> i64 {
        const LEN: usize = 4 * FRAME as usize;
        const MOST: i64 = 4;
        const _: () = assert!(Lane::KEEP - FRAME >= MOST * PACKET);
        let now = self.packets[t][m];
        let mono = |l: &Lane, from: i64, to: i64| (from..to).map(|p| l.sample(p)).map(|x| x[0] as f32 + x[1] as f32).collect::<Vec<_>>();
        let edge = MOST * PACKET;
        let all = mono(&self.lanes[t], at, at + LEN as i64);
        let one = mono(&self.lanes[m], at - edge, at + LEN as i64 + edge);
        let part = |k: i64| &one[(edge - k * PACKET) as usize..][..LEN];
        let rest = |k: i64| all.iter().zip(part(k)).map(|(x, y)| (x - y).powi(2)).sum::<f32>();
        let own: f32 = part(now).iter().map(|x| x * x).sum();
        let left = rest(now);
        // Almost silent, or right.
        if own < 16.0 * LEN as f32 || left < own / 2.0 {
            return now;
        }
        let best = (-MOST..=MOST).map(|k| (k, rest(k))).min_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
        if left - best.1 > own / 2.0 { best.0 } else { now }
    }

    /// Another source takes over the sound of the PC, exactly where the old one ends.
    /// `new` = what the new source gave so far, and how late it is.
    fn hand_over(&mut self, new: Option<(&Desk, i64)>) {
        let end = self.lanes[..self.count].iter().map(|l| l.next.max(l.flushed)).max().unwrap_or(0);
        for (i, l) in self.lanes[..self.count].iter_mut().enumerate() {
            (l.floor, l.next) = (end, i64::MIN / 2);
            if let Some((n, late)) = new.map(|n| (&n.0.lanes[i], n.1)) {
                let from = end.max(n.flushed - late);
                let v: Vec<i16> = (from..n.next.min(n.flushed + RATE) - late).flat_map(|p| {
                    let at = (p + late).rem_euclid(RATE) as usize * 2;
                    [n.buf[at], n.buf[at + 1]]
                }).collect();
                l.add(from, &v);
            }
        }
        self.plans.retain(|p| p.0 < end);
        if let Some((n, _)) = new {
            self.packets = n.packets;
        }
        match new {
            Some((n, late)) => self.plans.extend(n.plans.iter().map(|p| (p.0.saturating_sub(late).max(end), p.1.clone()))),
            None => self.plans.push_back((end, vec![])),
        }
    }
}

/// Each time a program starts or stops its sound, all streams of the pump are silent for 30 to 70 ms.
/// The speakers have the sound that is missing.
fn fill(mix: &mut [i16], speakers: &[i16]) {
    // One silent sample is not a hole.
    const LEAST: usize = 64 * 2;
    let mut from = 0;
    for i in 0..=mix.len() {
        if mix.get(i).is_none_or(|x| x.unsigned_abs() > 2) {
            if i - from >= LEAST {
                mix[from..i].copy_from_slice(&speakers[from..i]);
            }
            from = i + 1;
        }
    }
}

/// The sum of the tracks that are on.
fn sum_of(pcm: &[Pcm], on: &[bool], out: &mut [i16]) {
    for (k, o) in out.iter_mut().enumerate() {
        let sum: i32 = pcm.iter().zip(on).filter(|p| *p.1).map(|p| p.0[k] as i32).sum();
        *o = sum.clamp(-32768, 32767) as i16;
    }
}

/// A new pump, and the compare with the sound that is recorded now. The compare gives the lateness of its time stamps.
struct Probe {
    pump: Holder,
    desk: Option<Desk>,
    now: Vec<i16>,
    new: Vec<i16>,
    /// The streams before the subtraction.
    raw: [Vec<i16>; PARTS],
    /// The same after it.
    parts: [Vec<i16>; PARTS],
    tries: u32,
    /// Not before this place: a stream moved.
    wait: i64,
}

impl Probe {
    /// Half a second.
    const SAMPLES: usize = 26 * FRAME as usize * 2;
    /// So many times without an answer, about 5 s with sound. Then `Pump::LATE` must do. This is so when a program
    /// plays on another device than the default one, or when the device changes the sound.
    const TRIES: u32 = 8;

    fn new(pump: Holder) -> Self {
        Probe { pump, desk: None, now: vec![], new: vec![], raw: Default::default(), parts: Default::default(), tries: 0, wait: 0 }
    }

    /// The next frame: the sound that is recorded now, the sound of the pump, its streams, and its tracks.
    fn add(&mut self, now: &Option<Pcm>, new: &Option<Pcm>, raw: &[Pcm; PARTS], parts: &[Pcm; PARTS]) {
        self.now.extend(now.unwrap_or([0; FRAME as usize * 2]));
        self.new.extend(new.unwrap_or([0; FRAME as usize * 2]));
        self.raw.iter_mut().zip(raw).chain(self.parts.iter_mut().zip(parts)).for_each(|(v, pcm)| v.extend(pcm));
    }

    fn clear(&mut self) {
        self.now.clear();
        self.new.clear();
        self.raw.iter_mut().chain(&mut self.parts).for_each(|v| v.clear());
    }

    /// Some = this pump can take over, with this lateness.
    fn answer(&mut self) -> Option<i64> {
        if self.now.len() < Self::SAMPLES {
            return None;
        }
        let mut l = lag(&self.now, &self.new);
        // First the streams move to their right places. That is mostly enough.
        if l.is_none() && self.tries > 0 {
            l = self.each_alone();
        }
        if l.is_none() {
            self.tries += (self.new.iter().filter(|x| x.unsigned_abs() > 8).count() > Self::SAMPLES / 20) as u32;
            self.align();
        }
        self.clear();
        l.or((self.tries >= Self::TRIES).then_some(Pump::LATE))
    }

    /// Windows can give the sound of all programs with one of them a packet or two away from where the speakers have it. No
    /// move of a whole stream repairs that, but each track alone still has a clear place. When the tracks, each at its own
    /// place, are together the sound of the speakers, the first one counts: the game must fit to the picture, and the
    /// others are then 10 or 20 ms off.
    fn each_alone(&self) -> Option<i64> {
        let found: Vec<_> = self.parts.iter().map(|v| best_lag(&self.now, v).filter(|l| l.1 > 0.3)).collect();
        // The game has sound, be it only one shot, but no clear place: another program must not set the time for it.
        if found[GAME].is_none() && self.parts[GAME].iter().any(|x| x.unsigned_abs() > 8) {
            return None;
        }
        let found: Vec<_> = self.parts.iter().zip(found).filter_map(|(v, l)| l.map(|l| (v, l.0, l.1))).collect();
        let first = found.first()?.1;
        let mut sum = vec![0i32; self.now.len()];
        for (v, at, _) in &found {
            let by = at - first;
            let packets = (by as f64 / Grid::PACKET).round() as i64;
            if packets.abs() > 2 || (by - packets * PACKET).abs() > 3 {
                return None;
            }
            let from = (by * 2).clamp(0, v.len() as i64) as usize;
            let to = (-by * 2).clamp(0, v.len() as i64) as usize;
            sum[to..].iter_mut().zip(&v[from..]).for_each(|(s, x)| *s += *x as i32);
        }
        let sum: Vec<i16> = sum.iter().map(|x| (*x).clamp(-32768, 32767) as i16).collect();
        let all = lag(&self.now, &sum).filter(|l| (l - first).abs() < 4)?;
        // A sound that repeats fits at other places too, and then nobody knows which one is right. This search looks at all
        // places and needs 30 to 50 ms for each track, so it comes last.
        let (now, far) = (mono(&self.now), FAR as i64);
        let clear = |(v, at, like): &(&Vec<i16>, i64, f32)| {
            let alone = mono(v);
            (-far..=far).filter(|l| (l - at).abs() > PACKET / 2).all(|l| equal(&now, &alone, FAR, l) < like - 0.1)
        };
        found.iter().all(clear).then_some(all)
    }

    /// The time stamps can put a stream one or two packets away from the others. Then the sum is not the sound of the
    /// speakers, but each stream alone shows its place in it.
    fn align(&mut self) {
        let mut first = None;
        for (i, v) in self.raw.iter().enumerate() {
            let Some((l, _)) = best_lag(&self.now, v).filter(|l| l.1 > 0.3) else { continue };
            let by = l - *first.get_or_insert(l);
            let packets = (by as f64 / Grid::PACKET).round() * Grid::PACKET;
            // Another difference is not from the time stamps: the sound is not clear.
            if packets != 0.0 && (by - packets as i64).abs() < 4 {
                self.pump.moves.lock().unwrap().push((i, -packets as i64));
                // Until then, the old places are still on their way.
                self.wait = self.desk.as_ref().map_or(0, |d| d.lanes[i].next + RATE / 2);
            }
        }
    }
}

/// The encoder with the silence rule: silence costs no encoder work.
pub struct Coder {
    aac: Aac,
    silent: Arc<[u8]>,
    silent_run: u32,
    /// For a part: how many blocks in a row were the same as in the mix.
    same_run: u32,
    /// The part uses the frames of the mix.
    shares: bool,
}

impl Coder {
    pub fn new() -> Result<Self> {
        Ok(Coder { aac: Aac::new(AAC_BITRATE)?, silent: Arc::from(&SILENT_FRAME[..]), silent_run: 0, same_run: 0, shares: false })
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

    /// One frame of a part. `made` is the frame that the mix got for the block `mix`. While both have the same sound, for
    /// example when only the game plays, the part uses that frame and its own encoder has nothing to do.
    ///
    /// Frames overlap, so their windows must fit together. The part only switches where they do.
    pub fn part(&mut self, pcm: &mut [i16], sound: bool, mix: &[i16], made: Option<&Arc<[u8]>>, out: &mut dyn FnMut(Arc<[u8]>)) -> Result<()> {
        if !sound {
            pcm.fill(0);
        }
        // Windows adds noise of 1 to each stream, so the same sound differs by up to 2.
        let same = made.is_some() && pcm.iter().zip(mix).fold(0, |m, (x, y)| x.abs_diff(*y).max(m)) <= 2;
        self.same_run = if same { self.same_run.saturating_add(1) } else { 0 };
        if let (true, Some(f), false) = (std::mem::take(&mut self.shares), made, self.quiet() && !sound && !same) {
            self.silent_run = if sound { 0 } else { self.silent_run.saturating_add(1) };
            if same {
                self.aac.skip(pcm);
                self.shares = true;
                out(f.clone());
            } else {
                out(Arc::from(self.aac.catch_up(pcm, f)?));
            }
            return Ok(());
        }
        let mut own = None;
        self.frame(pcm, sound, &mut |f| own = Some(f))?;
        let Some(own) = own else { return Ok(()) };
        // Right after another sound stops, it still affects which windows the mix gets. So wait for `HISTORY` blocks.
        // A part that was silent from the start is ahead of the mix until its encoder runs, so `quiet` must be over.
        self.shares = self.same_run as usize >= crate::aac::HISTORY && !self.quiet() && made.is_some_and(|m| crate::aac::same_end(m, &own));
        out(own);
        Ok(())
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
/// `sh` must be from the same `wish`.
pub fn run(sh: Arc<AudioShared>, start_qpc: i64, wish: &Wish) -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        // All COM objects are gone when `run_inner` returns. Then COM can close.
        let r = run_inner(sh, start_qpc, wish);
        CoUninitialize();
        r
    }
}

fn run_inner(sh: Arc<AudioShared>, start_qpc: i64, wish: &Wish) -> Result<()> {
    println!("thread audio {}", unsafe { windows::Win32::System::Threading::GetCurrentThreadId() });
    unsafe {
        let freq = frequency();
        *sh.waker.lock().unwrap() = Some(std::thread::current());
        let moved = Arc::new(AtomicBool::new(false));
        let mut list = Listen::new(&moved)?;
        // No device worked. When Windows starts its audio service again, the list from before can stay dead.
        let mut stale = false;
        let mut coder = Coder::new()?;
        let (tracks, by_hand) = (sh.names.len(), wish.by_hand());
        // The microphone is the last track.
        let mic = tracks - wish.mic.is_some() as usize;
        // The devices. For chosen programs the speakers are not necessary.
        let mut sources: Vec<Source> = Vec::new();
        if let Some(d) = wish.desktop.as_ref().filter(|_| !by_hand) {
            sources.push(Source::new(eRender, d));
        }
        if let Some(m) = &wish.mic {
            sources.push(Source::new(eCapture, m));
        }
        let flushed = {
            // After an error the rings can end at different places.
            let mut r = sh.rings.lock().unwrap();
            let end = r.iter().map(|r| r.end()).max().unwrap_or(0);
            r.iter_mut().for_each(|r| r.fill(end));
            end as i64 * FRAME
        };
        let mut desk = Desk::new(tracks, mic, flushed);
        let mut coders: Vec<Coder> = vec![];
        // The sound of single programs, and how late it is. While it is there, it replaces the speakers.
        let mut pump: Option<(Holder, i64)> = None;
        // A new pump, until it takes over from the speakers.
        let mut next: Option<Probe> = None;
        let mut search_at = 0;
        // Sound of the PC since the last search. Without sound there is nothing to separate.
        let mut heard = false;
        // Programs whose sound Windows does not give, and when to try again.
        let mut refused: Vec<(u32, i64)> = vec![];
        let mut game = 0;
        // After an error the parts are there already.
        let mut split = sh.rings.lock().unwrap().len() > 1;

        let mut pcm = [0i16; FRAME as usize * 2];
        let mut parts_pcm = [[0i16; FRAME as usize * 2]; PARTS];
        let mut other_pcm = [[0i16; FRAME as usize * 2]; PARTS];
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
            let window = sh.game.load(Ordering::Relaxed);
            // The one pump that there is.
            let live = pump.as_ref().map(|p| &p.0).or(next.as_ref().map(|n| &n.pump));
            let failed = live.map_or(0, |p| p.failed.swap(0, Ordering::Relaxed));
            if failed != 0 {
                refused.push((failed, now + freq * 60));
            }
            let ended = failed != 0 || live.is_some_and(|p| p.gone.swap(false, Ordering::Relaxed));
            if ended || (window != game && !by_hand) {
                (game, search_at) = (window, 0);
                heard |= ended;
            }
            // Which programs get their own track? The search takes 1 ms, so it is rare. On a silent PC there is no search
            // and no pump: the change needs sound in any case, to measure the time stamps.
            // Windows can separate programs only in the sound of all devices together. So this is not possible
            // when the user chose one device: the others must not be in the clip.
            if now >= search_at && (by_hand || (heard && wish.desktop.as_deref() == Some(""))) {
                search_at = now + freq * if by_hand { 3 } else { 10 };
                heard = false;
                refused.retain(|r| r.1 > now);
                let bad = |p: u32| refused.iter().any(|r| r.0 == p);
                let plan = if by_hand {
                    let files: Vec<&str> = wish.programs.iter().take(PROGRAMS).map(|p| p.0.as_str()).collect();
                    chosen(&processes(&files), files.len(), &bad)
                } else {
                    let mut pid = 0;
                    if game != 0 {
                        use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::GetWindowThreadProcessId};
                        GetWindowThreadProcessId(HWND(game as *mut _), Some(&mut pid));
                    }
                    automatic(&processes(&[&VOICE[..], &MIXERS].concat()), pid, &bad)
                };
                match live {
                    _ if plan.is_empty() => {
                        next = None;
                        if pump.take().is_some() {
                            desk.hand_over(None);
                        }
                    }
                    Some(p) => *p.want.lock().unwrap() = plan,
                    None => next = Some(Probe::new(Pump::start(plan))),
                }
            }
            if let Some((p, late)) = &pump {
                desk.pour(p, *late, &to_pos, &sh);
                if p.state.load(Ordering::Relaxed) == 2 {
                    desk.hand_over(None);
                    (pump, search_at) = (None, now + freq);
                }
            }
            match next.as_ref().map_or(0, |n| n.pump.state.load(Ordering::Relaxed)) {
                2 => next = None,
                // For chosen programs there is no complete sound to compare with.
                1 if by_hand => {
                    let p = next.take().unwrap().pump;
                    crate::log::note(format!("{} of {} chosen programs have their own track", p.want.lock().unwrap().len(), wish.programs.len()));
                    desk.hand_over(None);
                    desk.pour(&p, Pump::LATE, &to_pos, &sh);
                    pump = Some((p, Pump::LATE));
                }
                1 => {
                    let n = next.as_mut().unwrap();
                    n.desk.get_or_insert_with(|| Desk::new(mic, mic, desk.flushed())).pour(&n.pump, 0, &to_pos, &sh);
                }
                _ => {}
            }
            if moved.swap(false, Ordering::Relaxed) {
                sources.iter_mut().for_each(|s| s.check_at = 0);
            }
            let mut missing = 0;
            // One device after the other: first the desktop sound, then the microphone.
            let mut opening = sources.iter().any(|s| s.pending.is_some());
            for s in sources.iter_mut() {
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
                let lane = if s.flow == eRender { &mut desk.speakers } else { &mut desk.lanes[mic] };
                if s.poll(lane, &to_pos, now_100ns, &sh).is_err() {
                    // The device is gone (unplugged, asleep). The mixer continues with silence.
                    crate::log::note(if s.flow == eRender { "Desktop sound: the device is gone" } else { "Microphone: the device is gone" });
                    s.client = None;
                    s.check_at = 0;
                }
                if s.client.is_none() && !(s.flow == eRender && pump.is_some()) {
                    missing |= if s.flow == eCapture { 2 } else { 1 };
                }
            }
            sh.missing.store(missing, Ordering::Relaxed);
            sh.opening.store(opening, Ordering::Relaxed);
            mark(1);
            let now_pos = to_pos(now_100ns);
            // More than one source: the parts get their own rings and encoders.
            if !split && tracks > 1 && (by_hand || pump.is_some() || sources.len() > 1) {
                split = true;
                let mut r = sh.rings.lock().unwrap();
                let parts: Vec<AudioRing> = (0..tracks).map(|i| r[0].twin(i == sh.first && !by_hand)).collect();
                r.extend(parts);
                // The encoders of the parts start with the next frame of the lanes.
                r[1..].iter_mut().for_each(|r| r.fill((desk.flushed() / FRAME) as u64));
            }
            while split && coders.len() < tracks {
                coders.push(Coder::new_quiet()?);
            }
            while desk.flushed() + FRAME <= now_pos - margin {
                let mut on = desk.frame(&mut parts_pcm);
                if let Some((n, mut d)) = next.as_mut().and_then(|n| n.desk.take().map(|d| (n, d))) {
                    d.frame(&mut other_pcm);
                    if d.flushed() < n.wait {
                        // A stream moves to its right place. Only then the compare is right.
                        n.clear();
                    } else {
                        n.add(&desk.mix, &d.mix, &d.raw.0, &other_pcm);
                    }
                    n.desk = Some(d);
                }
                if wish.mic.is_some() && on[mic] {
                    on[mic] = mic_level(&mut parts_pcm[mic], sh.mic_volume.load(Ordering::Relaxed));
                }
                // An open but silent player gives noise of 1 or 2. `lag` finds nothing in such sound.
                heard = heard || (0..mic).any(|i| on[i] && parts_pcm[i].iter().any(|x| x.unsigned_abs() > 8));
                let voice = wish.mic.is_some() && on[mic];
                sum_of(&[desk.mix.unwrap_or([0; FRAME as usize * 2]), parts_pcm[mic]], &[desk.mix.is_some(), voice], &mut pcm);
                let mut made = None;
                coder.frame(&mut pcm, desk.mix.is_some() || voice, &mut |f| {
                    made = Some(f.clone());
                    sh.rings.lock().unwrap()[0].push(f);
                })?;
                #[cfg(test)]
                for (i, h) in tests::HEARD.lock().unwrap().iter_mut().enumerate() {
                    h.extend(if on[i] { &parts_pcm[i] } else { &[0i16; FRAME as usize * 2] });
                }
                for (i, c) in coders.iter_mut().enumerate() {
                    c.part(&mut parts_pcm[i], on[i], &pcm, made.as_ref(), &mut |f| sh.rings.lock().unwrap()[i + 1].push(f))?;
                }
            }
            if let Some(late) = next.as_mut().and_then(|n| n.answer()) {
                let n = next.take().unwrap();
                let sure = n.tries < Probe::TRIES;
                println!("time stamps {late} samples late, measured: {sure}");
                let names: Vec<&str> = n.pump.want.lock().unwrap().iter().map(|t| NAMES[t.track]).collect();
                crate::log::note(format!("Own tracks: {}. Time stamps {late} samples late{}", names.join(", "), if sure { "" } else { " (not measured)" }));
                desk.hand_over(n.desk.as_ref().map(|d| (d, late)));
                pump = Some((n.pump, late));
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
        for s in sources.iter() {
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

    /// The PC slept for 8 hours. The sound must be there again at once, not after half a minute.
    #[test]
    fn after_a_long_sleep() {
        let mut d = Desk::new(5, 4, 0);
        let mut parts = [[0i16; FRAME as usize * 2]; PARTS];
        let t = std::time::Instant::now();
        while d.flushed() < 8 * 3600 * RATE {
            assert!(!d.frame(&mut parts).contains(&true));
        }
        println!("{} ms", t.elapsed().as_millis());
        assert!(t.elapsed().as_secs() < 8);
        // Sound from now on is there as before.
        let (at, sh) = (d.flushed(), AudioShared::new(5, Default::default(), &Wish::default()));
        d.lanes[0].put(at + 100, 480, Some(&[7; 960]), &sh);
        d.frame(&mut parts);
        assert_eq!((parts[0][199], parts[0][200], parts[0][1159], parts[0][1160]), (0, 7, 7, 0));
    }

    /// The sound of each track before the encoder, for the tests that ask for it.
    pub static HEARD: Mutex<Vec<Vec<i16>>> = Mutex::new(vec![]);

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
        assert_eq!((hears(&Wish { desktop: Some("".into()), ..Default::default() }), hears(&Wish::default())), (1, 0));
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

    /// Noise that nobody can hear: 8 of 32768. Each seed gives another one.
    fn noise(seed: u32) -> impl Iterator<Item = i16> {
        let mut s = seed.wrapping_mul(0x9E37_79B9) | 1;
        std::iter::repeat_with(move || {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            if s & 0x100 > 0 { 8 } else { -8 }
        })
    }

    /// A program that plays noise that nobody can hear (8 of 32768), for the tests below.
    #[test]
    #[ignore]
    fn plays_noise() {
        let Ok(seed) = std::env::var("OPENCLIP_NOISE") else { return };
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, HWND_MESSAGE};
        let seed: u32 = seed.parse().unwrap();
        let number = |n: &str| std::env::var(n).ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        let ms = number("OPENCLIP_MS").max(100);
        let child = (number("OPENCLIP_CHILD") > 0).then(|| std::process::Command::new(std::env::current_exe().unwrap()).args(["--ignored", "--exact", "audio::tests::plays_noise"])
            .envs([("OPENCLIP_NOISE", number("OPENCLIP_CHILD").to_string()), ("OPENCLIP_CHILD", "0".into())]).stdout(std::process::Stdio::null()).spawn().unwrap());
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let out: IAudioClient = default_device(&en, eRender).unwrap().0.Activate(CLSCTX_ALL, None).unwrap();
            out.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, ms as i64 * 10_000 + 1_000_000, 0, &FORMAT, None).unwrap();
            let r: IAudioRenderClient = out.GetService().unwrap();
            let n = 48 * ms;
            let p = r.GetBuffer(n).unwrap() as *mut i16;
            for (i, x) in noise(seed).take(n as usize).enumerate() {
                (*p.add(i * 2), *p.add(i * 2 + 1)) = (x, x);
            }
            r.ReleaseBuffer(n, 0).unwrap();
            // A window that nobody sees: with it, the program can be the game.
            let title: Vec<u16> = format!("openclip-noise-{seed}\0").encode_utf16().collect();
            let _w = CreateWindowExW(Default::default(), windows::core::w!("STATIC"), PCWSTR(title.as_ptr()), Default::default(), 0, 0, 0, 0, HWND_MESSAGE, None, None, None);
            out.Start().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(ms as u64));
        }
        child.into_iter().for_each(|mut c| drop(c.wait()));
    }

    /// Facts about Windows. A game with a child, a voice chat that ends after a while, and another program.
    #[test]
    #[ignore]
    fn rest_is_clean() {
        let play = |seed: u32, ms: u32, child: u32| std::process::Command::new(std::env::current_exe().unwrap()).args(["--ignored", "--exact", "audio::tests::plays_noise"])
            .envs([("OPENCLIP_NOISE", seed.to_string()), ("OPENCLIP_MS", ms.to_string()), ("OPENCLIP_CHILD", child.to_string())]).stdout(std::process::Stdio::null()).spawn().unwrap();
        // The game is a child of the launcher.
        let mut kids = [play(1, 9000, 4), play(2, 4500, 0), play(3, 9000, 0)];
        std::thread::sleep(std::time::Duration::from_millis(1200));
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            // The launcher, the voice chat, the other program, all without the voice chat.
            let plan = [(0, true), (1, true), (2, true), (1, false)];
            let mut open = vec![];
            let mut got: Vec<(Vec<f32>, Vec<i64>)> = vec![];
            let t = std::time::Instant::now();
            while t.elapsed().as_millis() < 6500 {
                // The streams start one after the other.
                if open.len() < 4 && t.elapsed().as_millis() as usize > open.len() * 137 {
                    let (k, only) = plan[open.len()];
                    open.push(open_program(kids[k].id(), only).unwrap());
                    got.push(Default::default());
                }
                std::thread::sleep(std::time::Duration::from_millis(8));
                for (o, g) in open.iter().zip(got.iter_mut()) {
                    packets(&o.1, 0, &mut |ts, n, d| {
                        assert_eq!(n, 480);
                        g.1.push(ts);
                        match d {
                            Some(d) => g.0.extend(d.chunks_exact(2).map(|s| s[0] as f32)),
                            None => g.0.resize(g.0.len() + n as usize, 0.0),
                        }
                    }).unwrap();
                }
            }
            let base = got[0].1[0];
            // The place of a packet: its time, on a grid of 10 ms.
            let grid = |ts: i64| ((ts - base) as f64 / 100_000.0).round() as i64;
            for (i, g) in got.iter().enumerate() {
                let off: Vec<f64> = g.1.iter().map(|t| (t - base) as f64 / 100_000.0).map(|x| (x - x.round()) * 480.0).collect();
                let holes = g.1.windows(2).filter(|w| grid(w[1]) != grid(w[0]) + 1).count();
                println!("stream {i}: {} packets, first at {}, off the grid {:.1} to {:.1} samples, {holes} holes", g.1.len(), grid(g.1[0]), off.iter().fold(9e9f64, |m, x| m.min(*x)), off.iter().fold(-9e9f64, |m, x| m.max(*x)));
            }
            // All on one line of samples.
            let all: Vec<Vec<f32>> = got.iter().map(|g| {
                let mut v = vec![0f32; 48000 * 8];
                for (k, ts) in g.1.iter().enumerate() {
                    let at = grid(*ts).max(0) as usize * 480;
                    v[at..at + 480].copy_from_slice(&g.0[k * 480..][..480]);
                }
                v
            }).collect();
            let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>() / a.len() as f32;
            for sec in 1..6 {
                let q = sec * 48000..sec * 48000 + 44000;
                let [l, v, o, x] = [0, 1, 2, 3].map(|i| &all[i][q.clone()]);
                let miss = x.iter().zip(l).zip(o).map(|((x, l), o)| (x - l - o).abs()).fold(0f32, f32::max);
                println!("second {sec}: power launcher {:.0}, voice {:.0}, other {:.0}, all without voice {:.0}; largest error of (all - launcher - other) {miss}", dot(l, l), dot(v, v), dot(o, o), dot(x, x));
            }
        }
        kids.iter_mut().for_each(|k| drop(k.wait()));
    }

    /// A copy of this program with another name that plays noise, and its noise.
    fn player(name: &str, seed: u32, ms: u32, child: u32) -> std::process::Child {
        let exe = std::env::temp_dir().join(name);
        let _ = std::fs::copy(std::env::current_exe().unwrap(), &exe);
        std::process::Command::new(exe).args(["--ignored", "--exact", "audio::tests::plays_noise"])
            .envs([("OPENCLIP_NOISE", seed.to_string()), ("OPENCLIP_MS", ms.to_string()), ("OPENCLIP_CHILD", child.to_string())]).stdout(std::process::Stdio::null()).spawn().unwrap()
    }

    /// Where the noise of a player starts in this sound. It must be there in second 2 to 3 of the noise.
    fn find(sound: &[i16], seed: u32) -> i64 {
        let (from, n) = (RATE as usize * 2, 6000);
        let part: Vec<f32> = noise(seed).skip(from).take(n).map(|x| x as f32).collect();
        let mono: Vec<f32> = sound.chunks_exact(2).map(|x| x[0] as f32).collect();
        let equal = |p: usize| mono[p..p + n].iter().zip(&part).map(|(a, b)| a * b).sum::<f32>();
        // The player started a moment before the recorder, or after it.
        (0..mono.len().saturating_sub(n).min(from * 5 / 2)).max_by(|a, b| equal(*a).total_cmp(&equal(*b))).unwrap() as i64 - from as i64
    }

    /// How strong is the noise that starts at `at`, in each half second? 1 = as loud as it was played.
    fn power(sound: &[i16], seed: u32, at: i64) -> Vec<f32> {
        let noise: Vec<i16> = noise(seed).take(sound.len() / 2).collect();
        let half = |h: usize| (h * 24000..(h + 1) * 24000).filter_map(|p| Some(sound[p * 2] as f32 * *noise.get(usize::try_from(p as i64 - at).ok()?)? as f32)).sum::<f32>() / 24000.0 / 64.0;
        (0..sound.len() / 48000).map(half).collect()
    }

    /// Runs the audio thread and gives the sound of all tracks: the raw one, not the one of the encoder.
    fn listen(wish: Wish, ms: u64, start: impl FnOnce(&AudioShared)) -> (Arc<AudioShared>, Vec<Vec<i16>>) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
        }
        let sh = AudioShared::new(30, Arc::new(AtomicU32::new(100)), &wish);
        *HEARD.lock().unwrap() = vec![vec![]; PARTS];
        let s2 = sh.clone();
        let t = std::thread::spawn(move || run(s2, qpc(), &wish));
        start(&sh);
        std::thread::sleep(std::time::Duration::from_millis(ms));
        sh.quit.store(true, Ordering::Relaxed);
        sh.wake();
        t.join().unwrap().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        for (name, r) in std::iter::once("Mix").chain(sh.names.iter().map(|n| n.as_str())).zip(sh.rings.lock().unwrap().iter()) {
            let sound = r.frames.iter().filter(|f| f[..] != SILENT_FRAME).count();
            println!("{name}: {} frames, {sound} with sound, {} KB", r.frames.len(), r.bytes() / 1000);
        }
        println!("late {}, jumps {}", sh.late.load(Ordering::Relaxed), sh.resyncs.load(Ordering::Relaxed));
        let heard = std::mem::take(&mut *HEARD.lock().unwrap());
        (sh, heard)
    }

    /// The hidden window of a player, when it is there.
    fn window_of(seed: u32) -> isize {
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, HWND_MESSAGE};
        let (t, title) = (std::time::Instant::now(), format!("openclip-noise-{seed}\0").encode_utf16().collect::<Vec<u16>>());
        loop {
            if let Ok(w) = unsafe { FindWindowExW(HWND_MESSAGE, None, PCWSTR::null(), PCWSTR(title.as_ptr())) } {
                return w.0 as isize;
            }
            assert!(t.elapsed().as_secs() < 20, "the player has no window");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Automatic: the game starts while another program plays. With a voice chat program, the pump runs already.
    #[test]
    #[ignore]
    fn game_starts_later() {
        let mut kids = vec![player("openclip-other.exe", 12, 15000, 0)];
        window_of(12);
        println!("voice chat: {:?}", chat());
        let (_, heard) = listen(Wish { desktop: Some("".into()), ..Default::default() }, 8000, |sh| {
            std::thread::sleep(std::time::Duration::from_secs(5));
            kids.push(player("openclip-game.exe", 11, 9000, 0));
            sh.game.store(window_of(11), Ordering::Relaxed);
        });
        kids.iter_mut().for_each(|k| drop(k.wait()));
        // The last seconds. The start of the game makes a hole, so the noise moves a little there.
        let end = RATE as usize * 2 * 11;
        let loud = |i: usize, seed: u32| {
            let v = &heard[i][end..end + RATE as usize * 2];
            let noise: Vec<i16> = noise(seed).take(RATE as usize * 13).collect();
            let equal = |p: usize, n: usize| v.chunks_exact(2).zip(&noise[p..]).take(n).map(|(a, b)| a[0] as f32 * *b as f32).sum::<f32>() / n as f32 / 64.0;
            let best = (0..noise.len() - RATE as usize).max_by(|a, b| equal(*a, 1000).total_cmp(&equal(*b, 1000))).unwrap();
            equal(best, RATE as usize)
        };
        let got = [loud(0, 11), loud(0, 12), loud(2, 11), loud(2, 12)];
        println!("game: {:.2} and {:.2}, other sounds: {:.2} and {:.2}", got[0], got[1], got[2], got[3]);
        assert!(got[0] > 0.9 && got[1] < 0.1 && got[2] < 0.1 && got[3] > 0.9);
    }

    /// Automatic, with a game that ends after some seconds and another program. Both play noise that nobody can hear.
    /// A voice chat program can run too. The noise of the game must not move when the pump takes over.
    #[test]
    #[ignore]
    fn automatic_tracks() {
        let mut kids = [player("openclip-game.exe", 11, 9000, 0), player("openclip-other.exe", 12, 17000, 0)];
        let window = window_of(11);
        println!("voice chat: {:?}", chat());
        let (_, heard) = listen(Wish { desktop: Some("".into()), ..Default::default() }, 15000, |sh| sh.game.store(window, Ordering::Relaxed));
        kids.iter_mut().for_each(|k| drop(k.wait()));
        let (at, got) = show(&heard, &[11, 12]);
        // When a stream ends, the others have a hole. Their time stamps then say the new place, a packet more or less.
        let after = (-2..=2).map(|k| power(&heard[2], 12, at[1] + k * 480)[24..28].iter().sum::<f32>() / 4.0).fold(0.0, f32::max);
        println!("after the end of the game: {after:.2}");
        // From second 5 to 7 all is separated, from 12 to 14 only the other program plays.
        let all = |i: usize, n: usize, from: usize, want: f32| got[i][n][from * 2..from * 2 + 4].iter().all(|x| (x - want).abs() < 0.1);
        // Windows can give the other program a packet earlier or later than the speakers have it. The game never moves.
        let is = |seed: u32, n: usize, k: i64, want: f32| power(&heard[2], seed, at[n] + k * 480)[10..14].iter().all(|x| (x - want).abs() < 0.1);
        assert!(all(0, 0, 5, 1.0) && (-1..=1).any(|k| is(12, 1, k, 1.0)) && after > 0.9);
        assert!((-9..=9).all(|k| is(11, 0, k, 0.0)), "the game is still in the other sounds");
        assert!(all(0, 1, 5, 0.0) && all(2, 0, 5, 0.0) && all(0, 1, 12, 0.0));
    }

    /// By hand: a launcher with its game, and a program that is not chosen.
    #[test]
    #[ignore]
    fn chosen_tracks() {
        let mut kids = [player("openclip-one.exe", 21, 8000, 0), player("openclip-two.exe", 22, 8000, 0), player("openclip-three.exe", 23, 8000, 0)];
        let programs = ["OpenClip-One.exe", "openclip-two.exe", "openclip-not-there.exe"].map(|n| (n.to_string(), n[9..].to_string())).to_vec();
        let (sh, heard) = listen(Wish { desktop: Some("".into()), programs, mic: None }, 7000, |_| ());
        kids.iter_mut().for_each(|k| drop(k.wait()));
        assert_eq!(sh.missing.load(Ordering::Relaxed), 0);
        let (_, got) = show(&heard, &[21, 22, 23]);
        // From second 2 to 5.
        let all = |i: usize, n: usize, want: f32| got[i][n][4..10].iter().all(|x| (x - want).abs() < 0.1);
        assert!(all(0, 0, 1.0) && all(1, 1, 1.0));
        assert!(all(0, 1, 0.0) && all(0, 2, 0.0) && all(1, 0, 0.0) && all(1, 2, 0.0));
        assert!(heard[2].iter().all(|x| *x == 0));
    }

    /// The place of each noise, and its power in each track: [track][noise]. What a track has at another place too is printed.
    fn show(heard: &[Vec<i16>], seeds: &[u32]) -> (Vec<i64>, Vec<Vec<Vec<f32>>>) {
        let all: Vec<i16> = (0..heard[0].len()).map(|k| heard.iter().map(|v| v.get(k).map_or(0, |x| *x as i32)).sum::<i32>().clamp(-32768, 32767) as i16).collect();
        let at: Vec<i64> = seeds.iter().map(|s| find(&all, *s)).collect();
        let text = |p: &[f32]| p.iter().map(|x| format!("{x:.2}")).collect::<Vec<_>>().join(" ");
        let got = heard.iter().enumerate().map(|(i, v)| seeds.iter().zip(&at).map(|(seed, at)| {
            let p = power(v, *seed, *at);
            if v.iter().any(|x| *x != 0) {
                println!("track {i}, noise {seed} at {at}: {}", text(&p));
                for by in (-6..=6).filter(|b| *b != 0).map(|b| b * 480) {
                    let q = power(v, *seed, at + by);
                    if q.iter().any(|x| x.abs() > 0.2) {
                        println!("  moved by {by}: {}", text(&q));
                    }
                }
            }
            p
        }).collect()).collect();
        (at, got)
    }

    /// Fact about Windows: can one program have the same stream two times?
    #[test]
    #[ignore]
    fn the_same_stream_twice() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let mut kid = player("openclip-one.exe", 21, 3000, 0);
        std::thread::sleep(std::time::Duration::from_millis(800));
        let mut all = vec![];
        for only in [true, true, false, false, true] {
            let t = std::time::Instant::now();
            let o = open_program(kid.id(), only);
            println!("only {only}: {:?} after {} ms", o.as_ref().err(), t.elapsed().as_millis());
            all.extend(o);
        }
        for ended in [false, true] {
            if ended {
                let _ = kid.wait();
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            for (i, o) in all.iter().enumerate() {
                let mut n = 0;
                let r = unsafe { packets(&o.1, 0, &mut |_, k, _| n += k) };
                println!("ended {ended}, stream {i}: {n} samples, {r:?}");
            }
        }
        for only in [true, false] {
            println!("open after the end, only {only}: {:?}", open_program(kid.id(), only).err());
        }
    }

    /// Which streams are necessary. `(pid, parent, born, name)`; names below 9 are voice chat programs.
    #[test]
    fn plans() {
        let list = |v: &[(u32, u32, i64, Option<usize>)]| v.iter().map(|p| Process { pid: p.0, parent: p.1, born: p.2, name: p.3 }).collect::<Vec<_>>();
        let t = |track, pid, only, minus: &[usize]| Take { track, pid, only, minus: minus.to_vec() };
        let ok = |_: u32| false;
        // Discord has 3 processes. The launcher 5 started the game 6. A mixer is 8.
        let all = list(&[(1, 0, 1, None), (2, 1, 2, Some(0)), (3, 2, 3, Some(0)), (4, 2, 4, Some(0)), (5, 1, 5, None), (6, 5, 6, None), (8, 1, 8, Some(VOICE.len()))]);
        let none = &all[..1];
        assert_eq!(automatic(none, 0, &ok), []);
        assert_eq!(automatic(&all[..6], 0, &ok), [t(1, 2, true, &[]), t(2, 2, false, &[])]);
        assert_eq!(automatic(&all[..6], 6, &ok), [t(0, 6, true, &[]), t(1, 2, true, &[]), t(2, 2, false, &[0])]);
        // The voice chat gives no sound, or the window of the game is gone.
        assert_eq!(automatic(&all[..6], 6, &|p| p == 2), [t(0, 6, true, &[]), t(2, 6, false, &[])]);
        assert_eq!(automatic(&all[..6], 77, &|p| p == 2), []);
        // With a mixer, all others go out of the rest.
        assert_eq!(automatic(&all, 6, &ok), [t(0, 6, true, &[]), t(1, 2, true, &[]), t(2, 8, false, &[0, 1])]);
        // The voice chat started the game. It is in the sound of the voice chat, and both are out of the rest.
        let child = list(&[(2, 0, 2, Some(0)), (6, 2, 6, None)]);
        assert_eq!(automatic(&child, 6, &ok), [t(0, 6, true, &[]), t(1, 2, true, &[0]), t(2, 2, false, &[])]);
        // The other way round, for example a voice chat in a game launcher.
        let other = list(&[(6, 0, 1, None), (2, 6, 2, Some(0))]);
        assert_eq!(automatic(&other, 6, &ok), [t(0, 6, true, &[1]), t(1, 2, true, &[]), t(2, 2, false, &[0])]);
        // By hand: launcher (0), game (2), and one that does not run (1).
        let hand = list(&[(5, 1, 5, Some(0)), (6, 5, 6, Some(2)), (7, 6, 7, None)]);
        assert_eq!(chosen(&hand, 3, &ok), [t(0, 5, true, &[2]), t(2, 6, true, &[])]);
        // Three in a row: each one without the next one only.
        let row = list(&[(5, 1, 5, Some(0)), (6, 5, 6, Some(1)), (7, 6, 7, Some(2))]);
        assert_eq!(chosen(&row, 3, &ok), [t(0, 5, true, &[1]), t(1, 6, true, &[2]), t(2, 7, true, &[])]);
        // The number of an ended parent is used again by a younger process.
        assert!(!inside(&list(&[(5, 1, 9, None), (6, 5, 6, None)]), 6, 5) && inside(&hand, 7, 5));
    }

    /// The tracks and their names.
    #[test]
    fn names_of_tracks() {
        let wish = |desktop: bool, programs: &[&str], mic: bool| Wish { desktop: desktop.then(String::new), programs: programs.iter().map(|p| (format!("{p}.exe"), p.to_string())).collect(), mic: mic.then(String::new) };
        assert_eq!(wish(true, &[], true).names(), ["Game", "Voice chat", "Other sounds", "Microphone"]);
        assert_eq!(wish(true, &["A", "B", "C", "D", "E"], true).names(), ["A", "B", "C", "D", "Microphone"]);
        assert_eq!(wish(false, &["A"], true).names(), ["Microphone"]);
        assert!(wish(false, &[], false).names().is_empty());
        let n = wish(true, &[], true).names();
        assert_eq!(labels(&n, &[false, false, true, true]), ["Game", "Voice chat", "Desktop sound", "Microphone"]);
        assert_eq!(labels(&n, &[true, false, true, true]), n);
    }

    /// Time stamps with jitter and holes give exact places.
    #[test]
    fn exact_places() {
        let mut seed = 3u32;
        let mut jitter = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) as i64 % 90_000 - 45_000
        };
        let mut two = [Grid::default(), Grid::default()];
        // The second stream has an own start.
        for (i, g) in two.iter_mut().enumerate() {
            for k in 0..16 {
                g.learn(5_000_000 + (k + i as i64 * 3) * 100_000 + jitter(), 480);
            }
        }
        let base = two[0].start(None);
        two[1].start(Some(base));
        // Packet number `k` of the PC, for each stream. Some are missing: one at 100, five at 200.
        for (i, g) in two.iter_mut().enumerate() {
            let mut wrong = 0;
            for k in (16 + i as i64 * 3..600).filter(|k| *k != 100 && !(200..205).contains(k)) {
                let p = g.place(5_000_000 + k * 100_000 + jitter(), 480);
                assert!((p - k * 480).abs() <= 480, "{i} {k} {p}");
                wrong += (p != k * 480) as i32;
            }
            assert!(wrong < 10, "{wrong}");
        }
    }

    /// A desk with 3 tracks that each have one value, from `from` to `to`.
    fn filled(values: [i16; 3], from: i64, to: i64) -> Desk {
        let sh = AudioShared::new(5, Default::default(), &Wish::default());
        let mut d = Desk::new(3, 3, 0);
        for (l, x) in d.lanes.iter_mut().zip(values) {
            l.put(from, to - from, Some(&vec![x; (to - from) as usize * 2]), &sh);
        }
        d
    }

    /// The sound of the next `n` frames of all tracks.
    fn frames(d: &mut Desk, n: usize) -> Vec<Vec<i16>> {
        let mut out = [[0i16; FRAME as usize * 2]; PARTS];
        let mut all = vec![vec![]; 3];
        for _ in 0..n {
            let on = d.frame(&mut out);
            (0..3).for_each(|i| all[i].extend(if on[i] { out[i].to_vec() } else { vec![0; 2048] }));
        }
        all
    }

    /// The sound that waits when another program gets a track stays right.
    #[test]
    fn sound_at_the_change() {
        let sh = AudioShared::new(5, Default::default(), &Wish::default());
        let t = |track, only, minus: &[usize]| Take { track, pid: 1, only, minus: minus.to_vec() };
        let is = |v: &[i16], from: usize, to: usize, x: i16| v[from * 2..to * 2].iter().all(|y| *y == x);
        let speakers = |to: i64| {
            let mut d = filled([0; 3], 0, to);
            d.speakers.put(0, to, Some(&vec![105; to as usize * 2]), &sh);
            d
        };
        // The speakers with 105, then the pump: game 100, voice 10, all without the voice 105. The pump is 40 samples late.
        let plan = vec![t(0, true, &[]), t(1, true, &[]), t(2, false, &[0])];
        let mut d = speakers(1500);
        let mut new = filled([100, 10, 105], 0, 4000);
        new.plans.push_back((200, plan.clone()));
        d.hand_over(Some((&new, 40)));
        // The game ends at 3000. The other two streams go on.
        d.plans.push_back((3000, vec![t(1, true, &[]), t(2, false, &[])]));
        d.lanes[0].put(3960, 1000, Some(&[0; 2000]), &sh);
        let v = frames(&mut d, 3);
        assert!(is(&v[0], 0, 1500, 0) && is(&v[0], 1500, 3000, 100));
        assert!(is(&v[1], 0, 1500, 0) && is(&v[1], 1500, 3072, 10));
        assert!(is(&v[2], 0, 1500, 105) && is(&v[2], 1500, 3000, 5) && is(&v[2], 3000, 3072, 105));
        // Back to the speakers: nothing goes out of their sound.
        let mut d = filled([100, 10, 105], 0, 1500);
        d.speakers.put(1400, 1000, Some(&[70; 2000]), &sh);
        d.plans.push_back((0, plan));
        d.hand_over(None);
        let v = frames(&mut d, 2);
        assert!(is(&v[2], 0, 1500, 5) && is(&v[2], 1500, 2048, 70) && is(&v[0], 1500, 2048, 0));
    }

    /// Windows drops two packets of the game, then one of the other stream. The game still goes out of the other sounds,
    /// except for a moment, and the mix never changes.
    #[test]
    fn packets_are_missing() {
        let sh = AudioShared::new(5, Default::default(), &Wish::default());
        let n = 60_000usize;
        let [game, other] = [1, 2].map(|s| noise(s).take(n).flat_map(|x| [x * 40, x * 40]).collect::<Vec<i16>>());
        let sum: Vec<i16> = game.iter().zip(&other).map(|(a, b)| a + b * 3).collect();
        let mut d = Desk::new(3, 3, 0);
        d.plans.push_back((0, vec![Take { track: 0, pid: 1, only: true, minus: vec![] }, Take { track: 2, pid: 1, only: false, minus: vec![0] }]));
        // The place is wrong from there on, as the time stamps can say it.
        let mut all = vec![vec![]; 3];
        let mut mix = vec![];
        for k in 0..n / 480 {
            let place = |change: usize, by: i64| k as i64 * 480 + if k >= change { by } else { 0 };
            let part = |v: &[i16]| v[k * 960..(k + 1) * 960].to_vec();
            d.lanes[0].put(place(40, 960), 480, Some(&part(&game)), &sh);
            d.lanes[2].put(place(80, 480), 480, Some(&part(&sum)), &sh);
            while d.flushed() + 7200 < k as i64 * 480 {
                frames(&mut d, 1).into_iter().zip(&mut all).for_each(|(v, a)| a.extend(v));
                mix.extend(d.mix.unwrap());
            }
        }
        // The power of the game in the other sounds, for each frame.
        let of = |f: usize| if f * 1024 > 80 * 480 { 480 } else { 0 };
        let left: Vec<f32> = (0..all[2].len() / 2048 - 1).map(|f| (f * 1024 + 480..f * 1024 + 1504).map(|p| all[2][p * 2] as f32 * game[(p - of(f)) * 2] as f32).sum::<f32>() / 1024.0 / 320.0 / 320.0).collect();
        let bad: Vec<usize> = (0..left.len()).filter(|f| left[*f].abs() > 0.3).collect();
        println!("{bad:?}");
        assert!(bad.len() <= 8 && bad.iter().all(|f| (15..24).contains(f) || (33..42).contains(f)), "{left:?}");
        // The game's own track has it at the same place as the mix.
        let same = |f: &usize| (f * 1024 + 480..f * 1024 + 1504).all(|p| all[0][p * 2] == game[(p - of(*f)) * 2]);
        let away: Vec<usize> = (0..left.len()).filter(|f| !same(f)).collect();
        assert!(away.iter().all(|f| (14..24).contains(f) || (32..42).contains(f)), "{away:?}");
        // The hole of one packet is in the mix too. With the speakers there is none.
        assert!(mix[..80 * 960] == sum[..80 * 960] && mix[80 * 960..81 * 960].iter().all(|x| *x == 0) && mix[81 * 960..][..9600] == sum[80 * 960..][..9600]);
        let mut hole = sum[..2048].to_vec();
        hole[500..1500].fill(0);
        hole[1700] = 0;
        fill(&mut hole, &sum[..2048]);
        assert!(hole[..1700] == sum[..1700] && hole[1700] == 0 && hole[1701..] == sum[1701..2048]);
    }

    /// Two tracks of a new pump, and one of them is a packet away from the other. It moves, then the lateness is right.
    #[test]
    fn tracks_find_their_place() {
        let sound: Vec<Vec<i16>> = [1, 2].map(|s| noise(s).take(60_000).flat_map(|x| [x * 40, x * 40]).collect()).to_vec();
        let mut p = Probe::new(Holder(Default::default()));
        let part = |v: &[i16], k: usize, late: usize| Pcm::try_from(&v[(3000 + k * FRAME as usize - late) * 2..][..FRAME as usize * 2]).unwrap();
        for (off, want) in [(480, None), (0, Some(700))] {
            for k in 0..26 {
                let (mut now, mut new) = ([0; FRAME as usize * 2], [0; FRAME as usize * 2]);
                sum_of(&[part(&sound[0], k, 0), part(&sound[1], k, 0)], &[true; 2], &mut now);
                let mut raw = [[0; FRAME as usize * 2]; PARTS];
                (raw[0], raw[2]) = (part(&sound[0], k, 700), part(&sound[1], k, 700 + off));
                sum_of(&raw, &[true; PARTS], &mut new);
                p.add(&Some(now), &Some(new), &raw, &raw);
            }
            assert_eq!(p.answer(), want);
            let moves = std::mem::take(&mut *p.pump.moves.lock().unwrap());
            assert_eq!(moves, if off > 0 { vec![(2, -480)] } else { vec![] });
        }
    }

    /// In the stream with all sound, the second program is some packets away from where the speakers have it.
    #[test]
    fn each_track_has_its_place() {
        let noises: Vec<Vec<i16>> = [1, 2, 3].map(|s| noise(s).take(60_000).flat_map(|x| [x * 40, x * 40]).collect()).to_vec();
        // The same sound again after `n` samples.
        let tone = |i: usize, n: usize| noises[i][..n * 2].iter().copied().cycle().take(120_000).collect::<Vec<i16>>();
        let soft: Vec<i16> = noises[0].iter().map(|x| x / 2).collect();
        let part = |v: &[i16], k: usize, late: usize| Pcm::try_from(&v[(3000 + k * FRAME as usize - late) * 2..][..FRAME as usize * 2]).unwrap();
        // The answer to the second try. `speakers` = sounds without delay, `tracks` = sounds with one.
        let ask = |speakers: &[&[i16]], tracks: &[(&[i16], usize)]| {
            let mut p = Probe::new(Holder(Default::default()));
            let mut last = None;
            for try_ in 0..2 {
                for k in try_ * 26..(try_ + 1) * 26 {
                    let (mut now, mut all) = ([0; FRAME as usize * 2], [0; FRAME as usize * 2]);
                    sum_of(&speakers.iter().map(|v| part(v, k, 0)).collect::<Vec<_>>(), &vec![true; speakers.len()], &mut now);
                    let mut parts = [[0; FRAME as usize * 2]; PARTS];
                    parts.iter_mut().zip(tracks).for_each(|(p, t)| *p = part(t.0, k, t.1));
                    sum_of(&parts, &[true; PARTS], &mut all);
                    let mut raw = parts;
                    raw[OTHER] = all;
                    p.add(&Some(now), &Some(all), &raw, &parts);
                }
                assert!(last.is_none(), "the first try moves the streams");
                last = p.answer();
            }
            last
        };
        let [a, b, c] = [0, 1, 2].map(|i| &noises[i][..]);
        for late in [1180, 220, 1660] {
            assert_eq!(ask(&[a, b], &[(a, 700), (b, late)]), Some(700), "{late}");
            assert_eq!(ask(&[&soft, b], &[(&soft, 700), (b, late)]), Some(700), "soft game, {late}");
        }
        assert_eq!(ask(&[a, b], &[(a, 700), (b, 700 + 3 * 480)]), None, "too far");
        assert_eq!(ask(&[a, b], &[(a, 700), (b, 940)]), None, "not whole packets");
        assert_eq!(ask(&[a, b, c], &[(a, 700), (b, 1180)]), None, "a sound that is in no track");
        assert_eq!(ask(&[a, b], &[(a, 700), (a, 1180)]), None, "two times the same sound, and one is not there");
        assert_eq!(ask(&[a, b], &[(a, 700), (a, 700)]), None, "the same at the same place");
        // All can also be wrong by the same distance: 1004 fits at 700 and 1704.
        for n in [960, 1440, 957, 959, 961, 963, 1003, 1004, 700, 250] {
            let (t, u) = (tone(0, n), tone(1, n));
            for at in [477, 479, 480, 481, 483, 700] {
                let right = |l: Option<i64>| l.is_none_or(|l| l == at as i64);
                assert!(right(ask(&[&t, b], &[(&t, at), (b, 960)])), "a tone fits at more than one place: {n}, {at}");
                assert!(right(ask(&[&t, &u], &[(&t, at), (&u, at + 480)])), "two tones fit at more than one place: {n}, {at}");
            }
        }
        let quiet: Vec<i16> = a.iter().map(|x| x / 5).collect();
        assert_eq!(ask(&[&quiet, b, c], &[(&quiet, 700), (b, 1180), (c, 1660)]), None, "the chat must not set the time for a quiet game");
        // 20 ms of sound in the second try.
        let shot: Vec<i16> = a.iter().enumerate().map(|(i, x)| if (88_000..89_920).contains(&i) { *x } else { 0 }).collect();
        assert_eq!(ask(&[&shot, b, c], &[(&shot, 700), (b, 1180), (c, 1660)]), None, "nor for a single shot");
        let silent = vec![0; quiet.len()];
        assert_eq!(ask(&[b, c], &[(&silent, 0), (b, 1180), (c, 1660)]), Some(1180), "a silent game does not stop the others");
    }

    /// The desktop sound opens, and the microphone after it. Opens the devices of this PC.
    #[test]
    #[ignore]
    fn one_device_after_the_other() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
        }
        let wish = Wish { desktop: Some("".into()), programs: vec![], mic: Some("".into()) };
        let sh = AudioShared::new(20, Arc::new(AtomicU32::new(100)), &wish);
        let s2 = sh.clone();
        let t = std::thread::spawn(move || run(s2, qpc(), &wish));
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

    fn first_of(names: &[&str]) -> Option<u32> {
        root(&processes(names), &|_| true)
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
