//! The log: what OpenClip does, what goes wrong, and the facts about the PC that explain a fault.
//! It is the text file `openclip-log.txt` next to the program. Nothing sends it.
//! Only events go in, never a line for each frame. Clip names, folders and the name of the user stay out.

use crate::settings::Settings;
use crate::num::F;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use crate::queue::{sync_channel, Receiver, Sender, TrySendError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Diagnostics::Debug::{SetUnhandledExceptionFilter, EXCEPTION_POINTERS};
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::{GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject, INFINITE};

/// A larger file loses its older half.
const MOST: usize = if cfg!(test) { 1 << 16 } else { 1 << 20 };
/// Windows counts the RAM like this.
const GB: f64 = (1u64 << 30) as f64;

/// Off in tests, and until `open` read the settings.
static ON: AtomicBool = AtomicBool::new(false);
static WHO: OnceLock<&str> = OnceLock::new();
static QUEUE: OnceLock<Sender<Job>> = OnceLock::new();
/// The last step of the start. An error of Windows does not tell where it happened.
static STEP: Mutex<&str> = Mutex::new("");

enum Job {
    /// The start of the line, the text, and whether it is a fault.
    Line(String, String, bool),
    /// The reason, and the facts about the PC.
    Facts(String, String),
    /// Flush repetitions and an optional final crash report before replying.
    Done(Sender<()>, Option<String>),
}

pub fn path() -> PathBuf {
    Settings::path().with_file_name("openclip-log.txt")
}

pub fn is_on() -> bool {
    ON.load(Ordering::Relaxed)
}

pub fn set(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// At the start of each process. `who` is its name in the log.
pub fn open(who: &'static str) {
    let _ = WHO.set(who);
    let (q, jobs) = sync_channel(1000);
    if std::thread::Builder::new().spawn(move || writer(jobs, &path())).is_ok() {
        let _ = QUEUE.set(q);
    }
    set(Settings::load().log);
    // The recorder sets its own ones after this: it also starts again.
    std::panic::set_hook(Box::new(|e| crash(&e.to_string())));
    unsafe { SetUnhandledExceptionFilter(Some(broken)) };
}

/// Something happened.
pub fn note(text: impl AsRef<str>) {
    put(text.as_ref(), false)
}

/// Something went wrong. The writer puts this line on the disk itself, and not only in the memory of Windows.
pub fn fault(text: impl AsRef<str>) {
    put(text.as_ref(), true)
}

pub fn step(name: &'static str) {
    *STEP.lock().unwrap() = name;
}

pub fn last_step() -> &'static str {
    *STEP.lock().unwrap()
}

/// A line that the file has already.
struct Same {
    text: String,
    count: u32,
    /// How often it came without a full line in the file.
    hidden: u32,
    at: Instant,
}

/// Does this line go into the file? A fault that comes again every two seconds must not fill it, also when
/// the lines of two faults take turns. `list`: the last lines, the newest one at the end.
fn again(list: &mut Vec<Same>, text: &str, now: Instant) -> Option<String> {
    let mut count = 1;
    if let Some(i) = list.iter().position(|s| s.text == text) {
        // No other line came between.
        let alone = i + 1 == list.len() && list[..i].iter().all(|s| s.hidden == 0);
        // Two events that take turns slowly are no fault. Each one keeps its time in the file.
        if alone || now.duration_since(list[i].at) <= Duration::from_secs(10) {
            let s = &mut list[i];
            (s.at, s.count) = (now, s.count + 1);
            count = s.count;
            if alone || count >= 10 {
                s.hidden += 1;
                let which = if alone { String::new() } else { format!(": {text}") };
                return (count >= 10 && count == 10u32.pow(count.ilog10())).then(|| format!("The same, {count} times now{which}"));
            }
        }
    }
    let before: String = hidden(list).iter().map(|l| format!("{l}\r\n")).collect();
    list.retain(|s| s.text != text);
    if list.len() == 8 {
        list.remove(0);
    }
    list.push(Same { text: text.into(), count, hidden: 0, at: now });
    Some(before + text)
}

/// What the file does not tell yet about lines that came again.
fn hidden(list: &mut [Same]) -> Vec<String> {
    let last = list.len().wrapping_sub(1);
    let alone = list.iter().filter(|s| s.hidden > 0).count() == 1;
    let tell = |(i, s): (usize, &mut Same)| match std::mem::take(&mut s.hidden) {
        0 => None,
        n if alone && i == last => Some(format!("(The line before came {} times)", n + 1)),
        n => Some(format!("(Came {n} more times: {})", s.text)),
    };
    list.iter_mut().enumerate().filter_map(tell).collect()
}

/// Never waits: neither the recording nor its new start after a fault may depend on the disk.
fn put(text: &str, bad: bool) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    send(Job::Line(stamp(bad), text, bad));
}

fn send(job: Job) {
    if let Some(q) = QUEUE.get() {
        // Full: the disk hangs, and the newest lines are lost.
        let _ = q.try_send(job);
    }
}

/// The one thread of this process that writes.
fn writer(jobs: Receiver<Job>, path: &Path) {
    let mut last = vec![];
    for job in jobs {
        match job {
            Job::Line(start, text, bad) => {
                if let Some(t) = again(&mut last, &text, Instant::now()) {
                    let lines: String = t.lines().map(|l| line(&start, l)).collect();
                    append(path, &lines, bad);
                }
            }
            // The user can turn the log off while the facts are on their way.
            Job::Facts(why, facts) if ON.load(Ordering::Relaxed) => {
                let end = repetitions(&mut last);
                append(path, &format!("{end}\r\n{why}{facts}\r\n"), false);
            }
            Job::Facts(..) => {}
            Job::Done(tell, crash) => {
                let mut end = repetitions(&mut last);
                if let Some(text) = &crash {
                    end.push_str(&line(&stamp(true), text));
                }
                if !end.is_empty() {
                    append(path, &end, crash.is_some());
                }
                let _ = tell.try_send(());
            }
        }
    }
}

fn repetitions(last: &mut Vec<Same>) -> String {
    let out = hidden(last).iter().map(|l| line(&stamp(false), l)).collect();
    last.clear();
    out
}

/// Before a process ends: waits until the lines are in the file, but not for a disk that hangs.
pub fn finish(most: Duration) {
    if let Some(q) = QUEUE.get() {
        written(q, most, None);
    }
}

/// True: all lines are in the file.
fn written(q: &Sender<Job>, most: Duration, crash: Option<String>) -> bool {
    let end = Instant::now() + most;
    let (tell, done) = sync_channel(1);
    let mut job = Job::Done(tell, crash);
    // The queue can be full. The writer makes room.
    while let Err(TrySendError::Full(j)) = q.try_send(job) {
        if Instant::now() >= end {
            return false;
        }
        job = j;
        std::thread::sleep(Duration::from_millis(5));
    }
    done.recv_timeout(end.saturating_duration_since(Instant::now())).is_ok()
}

/// The start of a line: the time of the event, and not of the write.
fn stamp(bad: bool) -> String {
    let t = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}  {:<8}  {}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds,
        WHO.get().unwrap_or(&""),
        if bad { "FAULT: " } else { "" }
    )
}

fn line(start: &str, text: &str) -> String {
    format!("{start}{}\r\n", private(text))
}

/// One process at a time. Otherwise a line of another process is lost while the file gets smaller.
struct Alone(HANDLE, bool);

impl Alone {
    fn wait() -> Alone {
        unsafe {
            let name = if cfg!(test) { w!("openclip_log_test") } else { w!("openclip_log") };
            let Ok(m) = CreateMutexW(None, false, name) else { return Alone(HANDLE::default(), false) };
            // Abandoned: the other process ended in the middle of it. Then it is ours.
            let got = WaitForSingleObject(m, INFINITE);
            Alone(m, got == WAIT_OBJECT_0 || got == WAIT_ABANDONED)
        }
    }
}

impl Drop for Alone {
    fn drop(&mut self) {
        unsafe {
            if self.1 {
                let _ = ReleaseMutex(self.0);
            }
            if !self.0.is_invalid() {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// An error has no place to go: the folder cannot be written.
fn append(path: &Path, text: &str, sure: bool) {
    let alone = Alone::wait();
    let Ok(mut f) = std::fs::File::options().append(true).create(true).open(path) else { return };
    let _ = f.write_all(text.as_bytes());
    if sure {
        let _ = f.sync_data();
    }
    let long = f.metadata().map_or(false, |m| m.len() > MOST as u64);
    drop(f);
    // Not alone: the file gets smaller another time.
    if long && alone.1 {
        if let Ok(all) = std::fs::read(path) {
            let _ = crate::settings::write_whole(path, &newer(&all));
        }
    }
}

/// Any process can rotate the file, even before the recorder knows the facts.
/// Keep the latest version line and its indented rows if they would be discarded.
fn newer(all: &[u8]) -> String {
    let from = all.len().saturating_sub(MOST / 2);
    let from = all[from..].iter().position(|b| *b == b'\n').map_or(from, |i| from + i + 1);
    let text = String::from_utf8_lossy(all);
    let mut head = String::new();
    if let Some(i) = text.rfind("\nOpenClip ").map(|i| i + 1).or_else(|| text.starts_with("OpenClip ").then_some(0)) {
        let mut rows = text[i..].split_inclusive('\n');
        head.push_str(rows.next().unwrap());
        head.extend(rows.take_while(|l| l.starts_with("  ")));
        if i >= from || head.len() > MOST / 2 {
            head.clear();
        }
    }
    format!("{head}(Older lines are gone, so the file stays small)\r\n\r\n{}", String::from_utf8_lossy(&all[from..]))
}

/// Users put this file on a public page. The name of their Windows account does not belong there.
fn private(text: &str) -> String {
    static ME: OnceLock<(String, String)> = OnceLock::new();
    let (home, name) = ME.get_or_init(|| {
        // One space, as in the lines.
        let of = |k: &str| std::env::var(k).unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
        (of("USERPROFILE"), of("USERNAME"))
    });
    hide(&hide(text, home, "%USERPROFILE%"), name, "<user>")
}

/// Replaces `what` where it is a whole word. Upper and lower case are the same.
fn hide(text: &str, what: &str, with: &str) -> String {
    let (t, w): (Vec<char>, Vec<char>) = (text.chars().collect(), what.chars().collect());
    if w.is_empty() {
        return text.to_string();
    }
    let same = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    let (mut out, mut i) = (String::new(), 0);
    while i < t.len() {
        let end = i + w.len();
        let here = end <= t.len() && t[i..end].iter().zip(&w).all(|(a, b)| same(*a, *b));
        let whole = (i == 0 || !t[i - 1].is_alphanumeric()) && t.get(end).map_or(true, |c| !c.is_alphanumeric());
        if here && whole {
            out.push_str(with);
            i = end;
        } else {
            out.push(t[i]);
            i += 1;
        }
    }
    out
}

// ---------------------------------------------------------------- a crash

/// The writer or the disk may be stuck. Never do file I/O on the crashing thread.
pub fn crash(text: &str) {
    if let Some(q) = QUEUE.get().filter(|_| is_on()) {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        written(q, Duration::from_millis(300), Some(format!("Crash: {text}")));
    }
}

/// A crash outside of our code, for example in the graphics driver: the code, and the file that it happened in.
pub unsafe fn crash_in(e: *const EXCEPTION_POINTERS) {
    let Some(r) = e.as_ref().and_then(|e| e.ExceptionRecord.as_ref()) else { return crash("unknown") };
    let mut m = HMODULE::default();
    let from = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    let mut name = [0u16; 512];
    let n = match GetModuleHandleExW(from, PCWSTR(r.ExceptionAddress as *const u16), &mut m) {
        Ok(_) => GetModuleFileNameW(m, &mut name) as usize,
        Err(_) => 0,
    };
    let name = String::from_utf16_lossy(&name[..n]);
    let name = name.rsplit('\\').next().filter(|n| !n.is_empty()).unwrap_or("an unknown place");
    crash(&format!("{:#010x} in {name} at {:#x}", r.ExceptionCode.0, (r.ExceptionAddress as usize).wrapping_sub(m.0 as usize)));
}

unsafe extern "system" fn broken(e: *const EXCEPTION_POINTERS) -> i32 {
    crash_in(e);
    0 // Windows goes on as without this.
}

// ---------------------------------------------------------------- the facts

/// The recorder starts, or the user turned the log on: the facts about the PC and the settings.
/// In a thread, because the start of the recording must not wait for it.
pub fn begin(why: &str, s: &Settings) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let mut first = format!("OpenClip {}\r\n", crate::update::VERSION);
    let (why, s) = (line(&stamp(false), why), s.clone());
    crate::go(move || {
        for l in unsafe { pc() } {
            first.push_str(&format!("  {}\r\n", private(&l)));
        }
        for (k, v) in facts(&s) {
            first.push_str(&format!("  {k}: {v}\r\n"));
        }
        if let Some(b) = crate::media::free_space(&s.folder) {
            first.push_str(&format!("  Free space for clips: {:.0} GB\r\n", F(b as f64 / 1e9)));
        }
        send(Job::Facts(why, first));
    });
}

/// The settings that can explain a fault. No folder, and no own text for the clip names.
fn facts(s: &Settings) -> Vec<(&'static str, String)> {
    let on = |b: bool| if b { "on" } else { "off" }.to_string();
    let own = |t: &str| if t.is_empty() { "automatic" } else { "chosen by the user" };
    vec![
        ("Keys", s.keys().iter().map(|k| format!("{} {} s", k.name(), k.seconds)).collect::<Vec<_>>().join(", ")),
        ("Recording key", s.record().map_or("none".into(), |k| k.name())),
        ("Video", format!("{}, {} fps, {} Mbit/s", if s.height == 0 { "size of the screen".into() } else { format!("{} lines", s.height) }, s.fps, s.bitrate)),
        ("4:3 games", if s.stretch { "stretched" } else { "black bars" }.into()),
        ("Format", if s.format == crate::codec::AUTO { "automatic" } else { crate::codec::Format::of(s.format).name() }.into()),
        ("Encoder", if s.encoder.is_empty() { own("").into() } else { s.encoder.clone() }),
        ("Recorded screen", own(&s.screen).into()),
        ("Only the game", on(s.only_game)),
        ("Only while a game runs", on(s.while_game)),
        ("Replay", if s.disk { "on the disk" } else { "in RAM" }.into()),
        ("Desktop sound", if s.desktop_audio { format!("on, device {}", own(&s.sound_device)) } else { on(false) }),
        ("Sound tracks", if s.by_hand { format!("by hand, {} programs", s.programs.len()) } else { "automatic".into() }),
        ("Microphone", if s.mic { format!("on, device {}, {} %", own(&s.mic_device), s.mic_volume) } else { on(false) }),
        ("Storage limit", if s.limit_gb == 0 { on(false) } else { format!("{} GB", s.limit_gb) }),
        ("Popup, sound, folders for games", [s.popup, s.sound, s.folders].map(on).join(", ")),
        ("Discord status, updates", [s.discord, s.updates].map(on).join(", ")),
    ]
}

/// What the user changed in the settings.
pub fn changes(old: &Settings, new: &Settings) {
    for ((k, a), (_, b)) in facts(old).into_iter().zip(facts(new)) {
        if a != b {
            note(format!("Setting changed. {k}: {b} (before: {a})"));
        }
    }
}

unsafe fn registry(key: PCWSTR, name: PCWSTR) -> Option<String> {
    let mut b = [0u16; 256];
    let mut n = std::mem::size_of_val(&b) as u32;
    let mut kind = REG_VALUE_TYPE::default();
    RegGetValueW(HKEY_LOCAL_MACHINE, key, name, RRF_RT_REG_SZ | RRF_RT_REG_DWORD, Some(&mut kind), Some(b.as_mut_ptr() as *mut _), Some(&mut n)).ok().ok()?;
    Some(if kind == REG_DWORD { (b[0] as u32 | (b[1] as u32) << 16).to_string() } else { utf16(&b) })
}

fn utf16(b: &[u16]) -> String {
    String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]).trim().to_string()
}

unsafe fn pc() -> Vec<String> {
    let mut out = vec![];
    let win = |n: PCWSTR| registry(w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"), n).unwrap_or("?".into());
    let build = win(w!("CurrentBuild"));
    // Windows 11 still calls itself "Windows 10" there.
    let name = if build.parse::<u32>().map_or(false, |b| b >= 22000) { 11 } else { 10 };
    out.push(format!("Windows {name}, version {}, build {build}.{}", win(w!("DisplayVersion")), win(w!("UBR"))));
    let cpu = registry(w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"), w!("ProcessorNameString"));
    out.push(format!("Processor: {}, {} threads", cpu.unwrap_or("?".into()), std::thread::available_parallelism().map_or(0, |n| n.get())));
    let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    if GlobalMemoryStatusEx(&mut m).is_ok() {
        out.push(format!("RAM: {:.1} GB, {:.1} GB free", F(m.ullTotalPhys as f64 / GB), F(m.ullAvailPhys as f64 / GB)));
    }
    let screens = crate::screens::list();
    let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() else { return out };
    for a in (0..).map_while(|i| f.EnumAdapters1(i).ok()) {
        let Ok(d) = a.GetDesc1() else { continue };
        // The slow card inside of Windows is there on each PC.
        if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let driver = a.CheckInterfaceSupport(&IDXGIDevice::IID).map_or("?".into(), |v| {
            [48, 32, 16, 0].map(|s| (v >> s & 0xffff).to_string()).join(".")
        });
        out.push(format!("Graphics card: {}, driver {driver}, {:.1} GB", utf16(&d.Description), F(d.DedicatedVideoMemory as f64 / GB)));
        for o in (0..).map_while(|i| a.EnumOutputs(i).ok()) {
            let Ok(d) = o.GetDesc() else { continue };
            let name = utf16(&d.DeviceName);
            let r = d.DesktopCoordinates;
            let hz = screens.iter().find(|s| s.name == name).map_or("?".into(), |s| s.hz.to_string());
            let hdr = o.cast::<IDXGIOutput6>().and_then(|o| o.GetDesc1()).map_or("?", |d| if d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 { "on" } else { "off" });
            let number = name.trim_start_matches(|c: char| !c.is_ascii_digit());
            let turned = if d.Rotation.0 > 1 { ", turned" } else { "" };
            out.push(format!("  Screen {number}: {} x {}, {hz} Hz, HDR {hdr}{turned}", r.right - r.left, r.bottom - r.top));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_line_again() {
        let (mut last, now) = (vec![], Instant::now());
        let mut got = vec![];
        for _ in 0..250 {
            got.extend(again(&mut last, "a", now));
        }
        assert_eq!(got, ["a", "The same, 10 times now", "The same, 100 times now"]);
        assert_eq!(again(&mut last, "b", now).unwrap(), "(The line before came 250 times)\r\nb");
        assert_eq!(again(&mut last, "c", now).unwrap(), "c");
    }

    /// 2026-12-29: no sound device worked for an hour. Two lines each second pushed all older lines out.
    #[test]
    fn two_faults_take_turns() {
        let (mut last, start) = (vec![], Instant::now());
        let mut got = vec![];
        for i in 0..3400u64 {
            let now = start + Duration::from_millis(i * 1020);
            // Sometimes the second one is faster.
            let two = if i % 90 == 7 { ["mic", "desktop"] } else { ["desktop", "mic"] };
            two.iter().for_each(|t| got.extend(again(&mut last, t, now)));
            if i == 2000 {
                got.extend(again(&mut last, "screen 3", now));
            }
        }
        let end = again(&mut last, "it works", start + Duration::from_secs(3470)).unwrap();
        let all = got.join("\r\n");
        assert!(all.lines().count() < 40, "{all}");
        assert!(all.contains("The same, 1000 times now: mic"), "{all}");
        assert!(all.ends_with("more times: mic)\r\nscreen 3"), "{all}");
        assert_eq!(end, "(Came 1399 more times: desktop)\r\n(Came 1399 more times: mic)\r\nit works");
    }

    /// The user goes from one screen to another: each time counts.
    #[test]
    fn slow_events_stay() {
        let (mut last, start) = (vec![], Instant::now());
        for i in 0..100u64 {
            let t = ["screen 1", "screen 2"][i as usize % 2];
            assert_eq!(again(&mut last, t, start + Duration::from_secs(i * 6)).unwrap(), t);
        }
        // Many different lines: the list stays short.
        for i in 0..100 {
            again(&mut last, &format!("line {i}"), start + Duration::from_secs(600)).unwrap();
        }
        assert_eq!(last.len(), 8);
    }

    #[test]
    fn no_user_name() {
        let h = |t: &str| hide(&hide(t, "C:\\Users\\Zoë", "%USERPROFILE%"), "Zoë", "<user>");
        assert_eq!(h("not found: c:\\users\\zoË\\Videos\\x"), "not found: %USERPROFILE%\\Videos\\x");
        assert_eq!(h("Headset (ZOË's AirPods)"), "Headset (<user>'s AirPods)");
        // Part of another word, and nothing to hide.
        assert_eq!(h("Zoëy C:\\Users\\Zoëy"), "Zoëy C:\\Users\\Zoëy");
        assert_eq!(hide("abc", "", "x"), "abc");
        // A name with one letter.
        assert_eq!(hide("J's headset, Joy", "j", "<user>"), "<user>'s headset, Joy");
        assert_eq!(hide("", "ab", "x"), "");
    }

    #[test]
    fn stays_small() {
        let p = std::env::temp_dir().join(format!("openclip-log-{}.txt", std::process::id()));
        std::fs::write(&p, "OpenClip 1\r\n  the pc\r\n\r\n").unwrap();
        let mut most = 0;
        for i in 0..30_000 {
            append(&p, &format!("line {i} {}\r\n", "x".repeat(50)), false);
            most = most.max(std::fs::metadata(&p).unwrap().len());
        }
        let t = std::fs::read_to_string(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert!(most < MOST as u64 + 1000 && t.len() > MOST / 4, "{most} {}", t.len());
        assert!(t.starts_with("OpenClip 1\r\n  the pc\r\n(Older lines") && t.ends_with("x\r\n") && t.contains("line 29999 "));
        // No line is cut, and none is missing in the part that is left.
        let nr: Vec<u32> = t.lines().filter_map(|l| l.strip_prefix("line ")?.split(' ').next()?.parse().ok()).collect();
        assert!(nr.windows(2).all(|w| w[0] + 1 == w[1]));
        assert_eq!(t.lines().filter(|l| l.starts_with("line ")).count() + 4, t.lines().count());
    }

    /// Several processes write before there are any facts. Here these are threads:
    /// each has its own file and its own handle to the lock.
    #[test]
    fn no_line_is_lost() {
        let p = std::env::temp_dir().join(format!("openclip-log-many-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&p);
        const N: usize = 4000;
        std::thread::scope(|s| {
            for n in 0..4 {
                let p = &p;
                s.spawn(move || (0..N).for_each(|i| append(p, &format!("{n} {i} end\r\n"), false)));
            }
        });
        let t = std::fs::read_to_string(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert!(t.contains("(Older lines"));
        let mut seen = 0;
        for n in 0..4 {
            let nr: Vec<usize> = t.lines().filter_map(|l| l.strip_prefix(&format!("{n} "))?.strip_suffix(" end")?.parse().ok()).collect();
            assert!(nr.windows(2).all(|w| w[0] + 1 == w[1]), "writer {n} lost a line");
            assert!(nr.last().map_or(true, |l| *l == N - 1), "writer {n} lost its end");
            seen += nr.len();
        }
        assert!(seen > 1000 && seen + 2 == t.lines().count(), "{seen}");
    }

    /// The disk hangs: the writer takes nothing. The caller goes on.
    #[test]
    fn the_caller_never_waits() {
        let p = std::env::temp_dir().join(format!("openclip-wait-{}.txt", std::process::id()));
        let (q, _jobs) = sync_channel(2);
        QUEUE.set(q).ok().unwrap();
        set(true);
        let t = std::time::Instant::now();
        (0..5000).for_each(|i| fault(format!("fault {i}")));
        set(false);
        assert!(t.elapsed().as_millis() < 1000);
        let t = std::time::Instant::now();
        finish(Duration::from_millis(50));
        assert!(t.elapsed().as_millis() < 1000);
        set(true);
        let t = Instant::now();
        crash("stuck writer");
        set(false);
        assert!(t.elapsed() < Duration::from_secs(1));
        // The facts come after the user turned the log off, and then while it is on.
        for on in [false, true] {
            set(on);
            let (q, jobs) = sync_channel(2);
            q.send(Job::Facts("why\r\n".into(), "facts\r\n".into())).unwrap();
            drop(q);
            writer(jobs, &p);
            set(false);
            assert_eq!(std::fs::remove_file(&p).is_ok(), on);
        }
        // The process ends with a full queue, and another process has the file for longer than a second.
        let (q, jobs) = sync_channel(2);
        for i in 0..2 {
            q.send(Job::Line(String::new(), format!("last {i}"), false)).unwrap();
        }
        std::thread::scope(|s| {
            let (tell, mut held) = sync_channel(1);
            let p = &p;
            s.spawn(move || {
                let _alone = Alone::wait();
                tell.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(1300));
                assert!(!p.exists(), "written while another process has the file");
            });
            held.next().unwrap();
            assert!(!written(&q, Duration::from_millis(50), None));
            s.spawn(move || writer(jobs, p));
            assert!(written(&q, Duration::from_secs(10), None));
            assert_eq!(std::fs::read_to_string(p).unwrap(), "last 0\r\nlast 1\r\n");
            drop(q);
        });
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn finish_reports_repetitions_once() {
        let p = std::env::temp_dir().join(format!("openclip-finish-{}.txt", std::process::id()));
        let (q, jobs) = sync_channel(4);
        std::thread::scope(|s| {
            s.spawn(|| writer(jobs, &p));
            for _ in 0..3 {
                q.send(Job::Line(String::new(), "repeat".into(), false)).unwrap();
            }
            assert!(written(&q, Duration::from_secs(10), None));
            assert!(std::fs::read_to_string(&p).unwrap().ends_with("(The line before came 3 times)\r\n"));
            assert!(written(&q, Duration::from_secs(10), Some("Crash: test".into())));
            drop(q);
        });
        let text = std::fs::read_to_string(&p).unwrap();
        std::fs::remove_file(p).unwrap();
        assert_eq!(text.matches("came 3 times").count(), 1);
        assert!(text.ends_with("FAULT: Crash: test\r\n"));
    }

    #[test]
    fn settings_have_no_folder() {
        let s = Settings { folder: "D:\\secret".into(), name: "secret {game}".into(), screen: "secret".into(), mic: true, mic_device: "secret".into(), by_hand: true, programs: vec![("secret".into(), "secret".into())], ..Default::default() };
        let t: String = facts(&s).into_iter().map(|f| format!("{}: {}\n", f.0, f.1)).collect();
        assert!(!t.contains("secret") && t.contains("F8 30 s"), "{t}");
    }

    #[test]
    #[ignore]
    fn this_pc() {
        let t = std::time::Instant::now();
        let l = unsafe { pc() };
        println!("{}\n{:.1} ms", l.join("\n"), t.elapsed().as_secs_f64() * 1e3);
    }
}
