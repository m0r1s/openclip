//! The background program: a tray icon, a small menu and the hotkey.
//! It has no window on screen. The settings window is a separate process,
//! so it costs no RAM while it is closed.

use crate::film;
use crate::recorder::{self, Config, Shared, STATE_RECORDING, WM_APP_SAVED};
use crate::settings::Settings;
use crate::num::F;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::System::Threading::{CreateMutexW, CreateProcessW, GetCurrentProcess, GetExitCodeProcess, TerminateProcess, WaitForSingleObject, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_APP_TRAY: u32 = WM_APP + 1;
/// The settings window posts this after it changed `openclip.ini`.
pub const WM_APP_RELOAD: u32 = WM_APP + 3;
/// The settings window asks for the state. The answer is 1 + the recorder state.
pub const WM_APP_STATUS: u32 = WM_APP + 4;
/// The settings window asks for a save.
pub const WM_APP_SAVE: u32 = WM_APP + 5;
/// The window pauses the recorder, or lets it go on.
pub const WM_APP_PAUSE: u32 = WM_APP + 6;
/// To the window: 0 = clip not saved, 1 = saved, 2 = a save starts, 3 = another state, 4 = there is a new version,
/// 5 = a recording was saved, 6 = it was not possible, 7 = its file is not ready yet,
/// 8 = no clip, because only the game is recorded and there was none, 9 = no clip, because the replay waits for a game.
pub const WM_APP_EVENT: u32 = WM_APP + 7;
/// The tray menu asks for one of the `CMD_` numbers.
pub const WM_APP_COMMAND: u32 = WM_APP + 8;
/// Questions of the window. All answers are one more than the value. 0 = an older recorder that does not know.
/// wParam: 1 = ms in the buffer, 2 = the keys that another program has (one bit for each), 3 = KB of a clip,
/// 4 = the technical values, which come as `WM_COPYDATA` to the window in lParam,
/// 5 = ms of the recording and one more (0 = there is none), 6 = 1 when another program has the key for it.
pub const WM_APP_INFO: u32 = WM_APP + 9;
pub const WINDOW_CLASS: PCWSTR = w!("openclip_main");
pub const UI_CLASS: PCWSTR = w!("openclip_ui");
/// The answer to `WM_APP_STATUS` while the recorder is paused.
pub const PAUSED: isize = 4;
/// The same while the recorder is off because no game runs.
pub const WAITS: isize = 5;

pub const CMD_SAVE: usize = 1;
pub const CMD_FOLDER: usize = 2;
pub const CMD_SETTINGS: usize = 3;
pub const CMD_AUTOSTART: usize = 5;
pub const CMD_QUIT: usize = 6;
pub const CMD_PAUSE: usize = 7;
/// The helper found the picture of a game.
pub const CMD_COVER: usize = 8;
/// Start or stop a recording.
pub const CMD_RECORD: usize = 9;
/// The number of the key for that, in `WM_HOTKEY`. The keys for clips have smaller ones.
const RECORD: usize = 9;
/// To a window that asks with `WM_APP_INFO` 4 and its handle: the technical values as text, in `WM_COPYDATA`.
pub const DATA_STATS: usize = 0x0c11;

const TIMER_STATE: usize = 1;
/// One second after another window came to the front.
const TIMER_FRONT: usize = 4;
const TIMER_FLASH: usize = 2;
/// One minute after the start, then once per day.
const TIMER_UPDATE: usize = 3;

/// The icons in the program file. The numbers are the order in `build.rs`.
#[derive(Clone, Copy, PartialEq)]
pub enum Mark {
    /// The logo, for the window.
    App = 1,
    /// White: recording.
    On = 2,
    /// Grey: not recording.
    Off = 3,
    /// Grey with pause bars in place of the triangle.
    Paused = 4,
    /// On a white tile: a clip was saved, or a recording goes on.
    Saved = 5,
}

/// Watches for sound devices that stay away. When the audio service of Windows hung, a process that lived through it
/// can get no device any more, but a new process gets one at once.
struct Deaf {
    missing: u32,
    since: Instant,
    /// After so many seconds a helper process tries the devices.
    next: u64,
    /// The first value of `next`. Longer after a new start for this reason, so OpenClip never starts again and again.
    first: u64,
    helper: Option<(HANDLE, Instant)>,
}

impl Deaf {
    fn new(again: bool) -> Deaf {
        let first = if again { 1800 } else { 120 };
        Deaf { missing: 0, since: Instant::now(), next: first, first, helper: None }
    }

    /// Is it time for the helper? `worked`: this process had a device already.
    fn due(&mut self, missing: u32, worked: bool, now: Instant) -> bool {
        if missing == 0 && worked {
            self.first = 120;
        }
        if missing & !self.missing != 0 {
            (self.since, self.next) = (now, self.first);
        }
        self.missing = missing;
        missing != 0 && (now - self.since).as_secs() >= self.next
    }

    /// The answer of the helper: the devices that it got. The number of a crash is larger.
    fn helps(&self, code: u32) -> bool {
        code <= 3 && code & self.missing != 0
    }
}

/// The recorder threads that hang in the graphics driver. Such a thread can still hold the screen, and then Windows gives
/// it to no other thread of this process (0x80070057). Only a new process gets it.
#[derive(Default)]
struct Stuck {
    threads: Vec<std::thread::JoinHandle<()>>,
    /// Since this time there is a thread that hangs, and no other one records.
    since: Option<Instant>,
    /// This process started for this reason. So it waits longer, and OpenClip never starts again and again.
    again: bool,
}

impl Stuck {
    /// A thread ends by itself when its call comes back.
    fn any(&mut self) -> bool {
        self.threads.retain(|t| !t.is_finished());
        !self.threads.is_empty()
    }

    /// Is it time for a new process? `age`: how long this one runs. A new thread first gets 10 s, that is some tries.
    fn due(&mut self, hangs: bool, records: bool, age: Duration, now: Instant) -> bool {
        if !hangs || records {
            self.since = None;
            return false;
        }
        let since = *self.since.get_or_insert(now);
        now - since >= Duration::from_secs(10) && age >= Duration::from_secs(if self.again { 600 } else { 60 })
    }
}

/// "Only while a game runs": is the recorder off now?
#[derive(Default)]
struct Rest {
    on: bool,
    /// Since this time nothing needs the recorder.
    idle: Option<Instant>,
}

impl Rest {
    /// `wanted`: a game runs, or there is another reason to record. True = the recorder must start or stop now.
    /// It goes on for `keep`, so long the last seconds of the game are in the buffer.
    fn turns(&mut self, wanted: bool, keep: Duration, now: Instant) -> bool {
        if wanted {
            self.idle = None;
            return std::mem::take(&mut self.on);
        }
        if self.on || now - *self.idle.get_or_insert(now) < keep {
            return false;
        }
        (self.on, self.idle) = (true, None);
        true
    }
}

struct App {
    hwnd: HWND,
    settings: Settings,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    icon: HICON,
    icon_mark: Option<Mark>,
    /// The icon and the text that Explorer has now.
    sent: Option<(Mark, String)>,
    flash: bool,
    /// The recorder is stopped by the user. It needs no work and no buffer then.
    paused: bool,
    rest: Rest,
    /// Keys that another program has: one bit for each key.
    keys_bad: u32,
    record_bad: bool,
    /// The user started a recording and did not see a popup for it.
    film_asked: bool,
    /// New settings wait for the end of the recording.
    later: bool,
    /// The settings could not be read, so nothing is recorded until they can.
    unread: bool,
    guard: recorder::Guard,
    deaf: Deaf,
    stuck: Stuck,
    last_saved: String,
    taskbar_created: u32,
    watch: crate::games::Watch,
    follow: crate::screens::Follow,
    /// The name of the screen that the user chose. None = automatic.
    chosen: Option<String>,
    /// The name of the screen that is recorded. Empty = the main screen.
    screen_now: String,
    /// The size of the screen when the recorder started. The clips have this size.
    sized: Option<(i32, i32)>,
    /// The last game that got its own picture size.
    sized_for: isize,
    /// Ends the thread that looks at the mouse buttons.
    mouse: Option<Arc<AtomicBool>>,
    discord: Option<crate::discord::Status>,
    /// What Discord shows now, and the games whose picture is not known.
    playing: Option<crate::discord::Playing>,
    no_cover: Vec<String>,
    /// For the log: the game that it has, and the frames and late frames of the last minute.
    noted: Option<String>,
    counted: (std::time::Instant, u64, u64),
}

static mut APP: *mut App = std::ptr::null_mut();

pub fn wide(s: &str) -> Vec<u16> {
    wide_path(s.as_ref())
}

/// A path for Windows.
pub fn wide_path(p: &std::path::Path) -> Vec<u16> {
    let mut v: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(p.as_os_str()).collect();
    v.push(0);
    v
}

pub unsafe fn load_icon(mark: Mark, n: i32) -> HICON {
    let exe = GetModuleHandleW(None).unwrap_or_default();
    LoadImageW(exe, PCWSTR(mark as usize as *const u16), IMAGE_ICON, n, n, LR_DEFAULTCOLOR).map(|h| HICON(h.0)).unwrap_or_default()
}

/// The program file. `winget` starts it through a link in another folder. The settings and the updates need the real
/// place.
pub fn exe() -> std::io::Result<std::path::PathBuf> {
    let p = std::env::current_exe()?;
    Ok(match std::fs::read_link(&p) {
        Ok(real) if real.is_absolute() => real,
        Ok(real) => p.with_file_name("").join(real),
        Err(_) => p,
    })
}

/// The text that starts a program. A `"` in a name, and each `\` before a `"`, needs one more `\`.
fn command_line(file: &std::path::Path, args: &[&std::ffi::OsStr]) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    const QUOTE: u16 = b'"' as u16;
    const BACK: u16 = b'\\' as u16;
    let mut line = vec![];
    for a in std::iter::once(&file.as_os_str()).chain(args) {
        line.push(QUOTE);
        let mut n = 0;
        for c in a.encode_wide() {
            if c == QUOTE {
                line.resize(line.len() + n + 1, BACK);
            }
            n = if c == BACK { n + 1 } else { 0 };
            line.push(c);
        }
        line.resize(line.len() + n, BACK);
        line.extend([QUOTE, b' ' as u16]);
    }
    line.push(0);
    line
}

/// Start OpenClip or another program file. `std::process` can do more, but it adds 60 KB.
pub fn start(file: &std::path::Path, args: &[&std::ffi::OsStr]) -> windows::core::Result<HANDLE> {
    let mut line = command_line(file, args);
    let info = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut p = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(None, PWSTR(line.as_mut_ptr()), None, None, false, PROCESS_CREATION_FLAGS(0), None, None, &info, &mut p)?;
        let _ = CloseHandle(p.hThread);
    }
    Ok(p.hProcess)
}

/// Start OpenClip again with these options.
pub fn again(args: &[&std::ffi::OsStr]) {
    if let Some(p) = exe().ok().and_then(|e| start(&e, args).ok()) {
        let _ = unsafe { CloseHandle(p) };
    }
}

/// Show a popup. It is its own process and gone after some seconds, so the recorder needs no drawing code in RAM.
fn popup(kind: &str, what: Option<&std::ffi::OsStr>) {
    unsafe {
        if !APP.is_null() {
            let app = &*APP;
            std::env::set_var(crate::toast::SCREEN, app.shared.screen.lock().unwrap().as_str());
        }
    }
    let mut args = vec!["--toast".as_ref(), kind.as_ref()];
    args.extend(what);
    again(&args);
}

/// Tell the window, when it is open.
unsafe fn tell(what: usize) {
    if let Ok(h) = FindWindowW(UI_CLASS, None) {
        let _ = PostMessageW(h, WM_APP_EVENT, WPARAM(what), LPARAM(0));
    }
}

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
/// Not "OpenClip": the older program in the `clip` project uses that name, and names here ignore upper case.
const RUN_NAME: PCWSTR = w!("OpenClip Recorder");

pub unsafe fn autostart_is_on() -> bool {
    let mut key = HKEY::default();
    if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_QUERY_VALUE, &mut key).is_err() {
        return false;
    }
    let on = RegQueryValueExW(key, RUN_NAME, None, None, None, None).is_ok();
    let _ = RegCloseKey(key);
    on
}

pub unsafe fn set_autostart(on: bool) {
    let mut key = HKEY::default();
    if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_SET_VALUE, &mut key).is_err() {
        return;
    }
    if on {
        let exe = crate::app::exe().unwrap_or_default();
        let value = wide(&format!("\"{}\"", exe.display()));
        let bytes = std::slice::from_raw_parts(value.as_ptr() as *const u8, value.len() * 2);
        let _ = RegSetValueExW(key, RUN_NAME, 0, REG_SZ, Some(bytes));
    } else {
        let _ = RegDeleteValueW(key, RUN_NAME);
    }
    let _ = RegCloseKey(key);
}

/// What the recorder needs from the settings.
pub fn config(s: &Settings) -> Config {
    Config {
        fps: s.fps,
        clip_seconds: s.longest(),
        rc: crate::encoder::RateControl::mean(s.bitrate),
        encoder: s.encoder.clone(),
        format: s.format,
        height: s.height,
        stretch: s.stretch,
        folder: s.folder.clone(),
        sound: s.wish(),
        disk: s.disk,
        only_game: s.only_game,
        test: false,
        probe: 0,
        trim: true,
        no_fill: false,
        no_direct: false,
        no_shader: false,
    }
}

impl App {
    fn naming(&self) -> recorder::Naming {
        let s = &self.settings;
        recorder::Naming { pattern: s.name.clone(), date: s.date, folders: s.folders }
    }

    /// The settings or the screens changed: which screen did the user choose?
    /// A chosen screen that is not there now counts as "automatic".
    unsafe fn find_screen(&mut self) {
        let id = &self.settings.screen;
        self.chosen = if id.is_empty() { None } else { crate::screens::list().into_iter().find(|s| s.id == *id).map(|s| s.name) };
    }

    /// Record the right screen. The replay goes on, and the picture keeps its size.
    /// Only a new game on a screen with another size starts the recorder again, so its clips are sharp.
    /// `sure`: see `Follow::look`.
    unsafe fn aim(&mut self, sure: bool) {
        let game = self.watch.playing.as_ref().map_or(0, |g| g.window);
        self.shared.window.store(game, Ordering::Relaxed);
        let auto = self.follow.look(self.watch.front(), game, sure);
        // With only the game, its screen is the right one, also while the user looks at another.
        let chosen = self.chosen.clone().filter(|_| !self.settings.only_game);
        let by_user = chosen.is_some();
        let want = if self.settings.only_game { crate::screens::shows(game).unwrap_or_default() } else { chosen.unwrap_or(auto) };
        if want.is_empty() || want == self.screen_now {
            return;
        }
        let size = |n: &str| crate::screens::list().iter().find(|s| s.name == n).map(|s| (s.at.2, s.at.3));
        // The user can also leave the game for a window on another screen. Its replay must stay then.
        let new_game = game != 0 && game != self.sized_for && crate::screens::shows(game).as_ref() == Some(&want);
        let other = self.sized != size(&want);
        if !self.rests() {
            crate::log::note(format!("Goes to screen {}", want.trim_start_matches(|c: char| !c.is_ascii_digit())));
        }
        self.screen_now = want;
        let again = other && (new_game || by_user) && !self.rests();
        // A recording must not end in the middle. It goes on with the size that it has.
        self.later |= again && self.filming();
        if again && !self.filming() {
            self.stop_recorder();
            self.start_recorder();
        } else {
            *self.shared.screen.lock().unwrap() = self.screen_now.clone();
            self.shared.screen_nr.fetch_add(1, Ordering::Relaxed);
        }
        self.sized_for = game;
    }

    /// The mouse buttons are not possible with `RegisterHotKey`. A hook would slow down each mouse move of a game.
    /// So a small thread looks 60 times per second if a button is down. It runs only when a key needs it.
    unsafe fn watch_mouse(&mut self) {
        if let Some(q) = self.mouse.take() {
            q.store(true, Ordering::Relaxed);
        }
        let keys: Vec<(usize, crate::settings::Key)> = {
            let record = self.settings.record().map(|k| (RECORD - 1, k));
            self.settings.keys().into_iter().enumerate().chain(record).filter(|k| k.1.is_mouse()).collect()
        };
        if keys.is_empty() {
            return;
        }
        let quit = Arc::new(AtomicBool::new(false));
        self.mouse = Some(quit.clone());
        let hwnd = self.hwnd.0 as isize;
        crate::go(move || {
            // The user can still hold the button that they chose just now.
            let mut was = vec![true; keys.len()];
            while !quit.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(15));
                for ((i, k), was) in keys.iter().zip(&mut was) {
                    let down = |vk: u32| unsafe { GetAsyncKeyState(vk as i32) } < 0;
                    let now = down(k.vk);
                    if now && !std::mem::replace(was, now) {
                        let mods = down(0x12) as u32 | (down(0x11) as u32) << 1 | (down(0x10) as u32) << 2 | ((down(0x5b) || down(0x5c)) as u32) << 3;
                        if mods == k.mods {
                            let _ = unsafe { PostMessageW(HWND(hwnd as *mut _), WM_HOTKEY, WPARAM(i + 1), LPARAM(0)) };
                        }
                    }
                    *was = now;
                }
            }
        });
    }

    /// Tell Discord which game runs. Only while OpenClip records.
    unsafe fn tell_discord(&mut self) {
        if !self.settings.discord {
            (self.discord, self.playing) = (None, None);
            return;
        }
        let game = self.watch.playing.clone().filter(|_| !self.paused);
        let new = game.map(|g| {
            // The same game as before: its picture is known.
            let known = self.playing.as_ref().filter(|p| p.game == g.name && !p.cover.is_empty()).map(|p| p.cover.clone());
            let asked = self.no_cover.contains(&g.name);
            let cover = known.or_else(|| if asked { None } else { crate::discord::cover(&g.name) }).unwrap_or_default();
            if cover.is_empty() && !asked {
                self.no_cover.push(g.name.clone());
                crate::ui::open_window(&["--cover".to_string(), g.name.clone(), g.exe.clone()]);
            }
            crate::discord::Playing { game: g.name, since: g.since, cover }
        });
        if new != self.playing {
            self.playing = new;
            self.discord.get_or_insert_with(crate::discord::Status::new).show(self.playing.clone());
        }
    }

    /// The technical values, one in each line.
    unsafe fn stats(&self) -> String {
        use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2};
        use windows::Win32::System::Threading::GetProcessTimes;
        let s = self.shared.stats.lock().unwrap().clone();
        let me = GetCurrentProcess();
        let mut m = PROCESS_MEMORY_COUNTERS_EX2::default();
        let _ = K32GetProcessMemoryInfo(me, &mut m as *mut _ as *mut PROCESS_MEMORY_COUNTERS, std::mem::size_of_val(&m) as u32);
        let mut t = [FILETIME::default(); 4];
        let [a, b, c, d] = &mut t;
        let _ = GetProcessTimes(me, a, b, c, d);
        let ms = |f: &FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) / 10_000;
        format!(
            "screen={}\nsrc_w={}\nsrc_h={}\nhz={:.0}\nw={}\nh={}\nfps={}\nencoder={}\nconversion={}\nlimit={}\nms={}\nframes={}\nlate={}\nimages={}\nencoded={}\nbytes={}\nring={}\nram={}\ndisk={}\nlost={}\nsound={}\ntracks={}\nsound_device={}\nmic_device={}\nopens={}\njumps={}\nsaved_ms={}\nsaved_bytes={}\nprivate={}\nworking={}\ncpu_ms={}\nfails={}",
            s.screen, s.source.0, s.source.1, F(s.source.2), s.video.0, s.video.1, s.video.2, s.encoder, s.conversion, s.limit, s.ms, s.frames, s.late, s.images, s.encoded, s.bytes,
            s.ring, s.ram, s.disk as u32, s.lost, s.sound, s.tracks, s.devices[0], s.devices[1], s.opens, s.jumps, s.saved.0, s.saved.1,
            m.PrivateUsage, m.PrivateWorkingSetSize, ms(&t[2]) + ms(&t[3]), self.shared.fails.load(Ordering::Relaxed)
        )
    }

    /// The recorder is off: the user paused it, or it waits for a game.
    fn rests(&self) -> bool {
        self.paused || self.rest.on
    }

    /// Start the recorder, or wait for a game first.
    unsafe fn begin(&mut self) {
        if self.settings.while_game {
            self.watch.see();
        }
        self.rest = Rest { on: self.settings.while_game && self.watch.playing.is_none(), idle: None };
        if self.rest.on {
            crate::log::note("The replay waits for a game");
        } else {
            self.start_recorder();
        }
    }

    /// Start the recorder with a game, and stop it `keep` after its end. A recording always goes on.
    unsafe fn follow_game(&mut self, keep: Duration) {
        let wanted = !self.settings.while_game || self.watch.playing.is_some() || self.filming();
        if self.paused || !self.rest.turns(wanted, keep, Instant::now()) {
            return;
        }
        if self.rest.on {
            crate::log::note("The replay waits for a game");
            self.stop_recorder();
        } else {
            self.start_recorder();
        }
        self.tray(NIM_MODIFY);
        tell(3);
    }

    /// So long the buffer still has pictures of a game that ended.
    fn keep(&self) -> Duration {
        Duration::from_secs(self.settings.longest() as u64)
    }

    fn start_recorder(&mut self) {
        let film = self.filming();
        self.shared = Shared::new();
        // A recording goes on in a new file.
        self.shared.film.store(film, Ordering::Relaxed);
        self.later = false;
        self.shared.notify.store(self.hwnd.0 as isize, Ordering::Relaxed);
        *self.shared.name.lock().unwrap() = self.naming();
        *self.shared.screen.lock().unwrap() = self.screen_now.clone();
        self.shared.window.store(self.watch.playing.as_ref().map_or(0, |g| g.window), Ordering::Relaxed);
        self.shared.mic_volume.store(self.settings.mic_volume, Ordering::Relaxed);
        // The main screen has its left upper corner at 0, 0.
        let now = &self.screen_now;
        self.sized = crate::screens::list().iter().find(|s| if now.is_empty() { (s.at.0, s.at.1) == (0, 0) } else { s.name == *now }).map(|s| (s.at.2, s.at.3));
        self.guard = Default::default();
        let (cfg, shared) = (config(&self.settings), self.shared.clone());
        self.thread = Some(crate::go(move || recorder::run(cfg, shared)));
    }

    /// Which game is in front? Every two seconds, for the length of the buffer.
    unsafe fn look(&mut self) {
        self.watch.look(self.settings.longest() as usize / 2);
        let game = self.watch.playing.as_ref().map(|g| g.name.clone());
        if game != self.noted {
            crate::log::note(game.as_ref().map_or("The game is closed".to_string(), |g| format!("Game: {g}")));
            self.noted = game;
        }
        *self.shared.film_game.lock().unwrap() = self.game(1);
        self.aim(false);
        self.follow_game(self.keep());
        self.tell_discord();
    }

    /// The game of the last looks. With only the game in the picture, it counts also when the user was in a chat.
    fn game(&self, looks: usize) -> Option<String> {
        self.watch.game(looks).or_else(|| self.watch.playing.as_ref().filter(|_| self.settings.only_game).map(|g| g.name.clone()))
    }

    /// Only the game is recorded, and there is no game. The user must know why no clip comes.
    fn no_game(&self) {
        crate::log::note("No clip: only the game is recorded, and there was no game");
        unsafe { tell(8) };
        if self.settings.popup || self.settings.sound {
            popup("nogame", None);
        }
    }

    /// Save a clip with the length of key `i`.
    unsafe fn save(&mut self, i: usize) {
        let Some(k) = self.settings.keys().get(i).copied() else { return };
        if self.paused {
            return;
        }
        if self.rest.on {
            crate::log::note("No clip: the replay waits for a game");
            tell(9);
            if self.settings.popup || self.settings.sound {
                popup("waitsave", None);
            }
            return;
        }
        // While the recorder tries to start again there is no replay. The user must know that at once.
        if self.shared.state.load(Ordering::Relaxed) == recorder::STATE_ERROR {
            crate::log::note("No clip: the recorder does not work at the moment");
            return recorder::saved(&self.shared, None);
        }
        if self.settings.only_game && self.shared.unseen.load(Ordering::Relaxed) >= k.seconds * 1000 {
            return self.no_game();
        }
        tell(2);
        // Not all of `look`: it can stop a recorder that has no game any more, and this clip with it.
        self.watch.look(self.settings.longest() as usize / 2);
        *self.shared.game.lock().unwrap() = self.game(k.seconds as usize / 2);
        self.shared.save.fetch_max(k.seconds, Ordering::Relaxed);
    }

    fn filming(&self) -> bool {
        self.shared.film.load(Ordering::Relaxed)
    }

    /// Start a recording, or stop it. The replay goes on in both cases.
    unsafe fn film(&mut self) {
        let on = !self.filming();
        if on && self.settings.only_game {
            self.watch.see();
            if self.watch.playing.is_none() {
                return self.no_game();
            }
        }
        crate::log::note(if on { "The user starts a recording" } else { "The user stops the recording" });
        if on {
            if self.paused {
                self.pause();
            }
            self.look();
            // The user wants a recording, also without a game.
            if std::mem::take(&mut self.rest.on) {
                self.start_recorder();
            }
            self.film_asked = true;
        }
        self.shared.film.store(on, Ordering::Relaxed);
        // It had not started yet, so no message about its end comes.
        if !on && self.later && self.shared.film_ms.load(Ordering::Relaxed) == 0 {
            self.stop_recorder();
            self.start_recorder();
        }
        self.tray(NIM_MODIFY);
        tell(3);
    }

    /// A recording started or ended. `what` is one of the numbers in film.rs.
    unsafe fn film_event(&mut self, what: usize) {
        if what == film::STARTED {
            if std::mem::take(&mut self.film_asked) && self.settings.popup {
                popup("filming", None);
            }
        } else {
            let path = film::done(what);
            let kind = match what {
                film::SAVED => "filmed",
                film::FULL => "filmfull",
                film::KEPT => "filmkept",
                _ => "filmfailed",
            };
            popup(kind, path.as_ref().map(|p| p.as_os_str()));
            tell(if path.is_some() { 5 } else if what == film::KEPT { 7 } else { 6 });
            if path.is_some() {
                self.tidy();
            }
            if self.later && !self.filming() && !self.rests() {
                self.stop_recorder();
                self.start_recorder();
            }
        }
        self.tray(NIM_MODIFY);
        tell(3);
    }

    /// Too many clips? Its own process looks at the files.
    fn tidy(&self) {
        if self.settings.limit_gb > 0 {
            crate::ui::open_window(&["--tidy".to_string()]);
        }
    }

    /// Does the recorder still work? If not, tell the user and start it again.
    unsafe fn check(&mut self) {
        if self.rests() {
            self.stuck.since = None;
            return;
        }
        let s = &self.shared;
        if self.counted.0.elapsed().as_secs() >= 60 {
            let now = s.stats.lock().map_or((0, 0), |s| (s.frames, s.late));
            let (_, frames, late) = std::mem::replace(&mut self.counted, (std::time::Instant::now(), now.0, now.1));
            // A new recorder counts from zero. One late frame in a minute says nothing.
            if now.0 > frames && now.1 >= late && (now.1 - late) * 200 > now.0 - frames {
                crate::log::note(format!("The PC was too slow for {} of the last {} frames", now.1 - late, now.0 - frames));
            }
        }
        // A thread that is gone has no beat, so this finds it too.
        let (state, fails, beat) = (s.state.load(Ordering::Relaxed), s.fails.load(Ordering::Relaxed), s.beat.load(Ordering::Relaxed));
        let (hangs, age) = (self.stuck.any(), crate::START.get().map_or(Duration::ZERO, |t| t.elapsed()));
        if self.stuck.due(hangs, state == STATE_RECORDING, age, Instant::now()) {
            crate::log::fault("The thread that hangs keeps the screen, so OpenClip starts again");
            return self.renew("--stuck");
        }
        match self.guard.look(state, fails, beat) {
            Some(recorder::Alarm::Stopped) => popup("stopped", None),
            Some(recorder::Alarm::Again) => {
                crate::log::note("The recorder works again");
                popup("again", None)
            }
            Some(recorder::Alarm::Hangs) => {
                crate::log::fault(format!("The recorder hangs and gets a new thread, last step \"{}\"", crate::log::last_step().trim()));
                popup("stopped", None);
                // Do not wait for a thread that hangs. It ends by itself when its call comes back.
                self.shared.quit.store(true, Ordering::Relaxed);
                self.stuck.threads.extend(self.thread.take());
                if self.shared.save.swap(0, Ordering::Relaxed) > 0 {
                    recorder::saved(&self.shared, None);
                }
                let guard = std::mem::take(&mut self.guard);
                self.start_recorder();
                self.guard = guard;
            }
            None => return,
        }
        tell(3);
    }

    /// Go on in a new process. `why` is its option. A recording goes on in a new file.
    unsafe fn renew(&self, why: &str) {
        let mut args = vec!["--again".as_ref(), why.as_ref()];
        if self.filming() {
            args.push("--film".as_ref());
        }
        if let Some(p) = exe().ok().and_then(|e| start(&e, &args).ok()) {
            let _ = CloseHandle(p);
            // The new one waits until this one is gone.
            let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    /// Is the sound away for long? When another process gets it, only a new start helps. Never during a recording,
    /// and not while Windows still works on an open: one more process that asks can only make a hang worse.
    unsafe fn listen(&mut self) {
        let (missing, worked, opening) = self.shared.stats.lock().map_or((0, false, false), |s| (s.missing, s.opens > 0, s.opening));
        let due = self.deaf.due(missing, worked, Instant::now());
        if let Some((p, at)) = self.deaf.helper {
            let mut code = u32::MAX;
            if WaitForSingleObject(p, 0) == WAIT_OBJECT_0 {
                let _ = GetExitCodeProcess(p, &mut code);
            } else if at.elapsed().as_secs() < 60 {
                return;
            } else {
                let _ = TerminateProcess(p, 0);
            }
            let _ = CloseHandle(p);
            self.deaf.helper = None;
            let (helps, free) = (self.deaf.helps(code), !self.rests() && !self.filming());
            crate::log::note(format!("No sound device, but another process gets: {}", ["none", "desktop sound", "the microphone", "both"].get(code as usize).unwrap_or(&"no answer")));
            if helps && free {
                self.renew("--sound");
            }
        } else if due && !opening && !self.rests() && !self.filming() {
            self.deaf.next = (self.deaf.next * 2).min((Instant::now() - self.deaf.since).as_secs() + 3600);
            self.deaf.helper = exe().ok().and_then(|e| start(&e, &["--hears".as_ref()]).ok()).map(|p| (p, Instant::now()));
        }
    }

    /// Stop the recorder and free its buffer, or start it again.
    unsafe fn pause(&mut self) {
        self.paused = !self.paused;
        crate::log::note(if self.paused { "The user pauses the replay" } else { "The replay goes on" });
        if self.paused {
            self.shared.film.store(false, Ordering::Relaxed);
            self.stop_recorder();
        } else {
            self.begin();
        }
        self.tray(NIM_MODIFY);
        tell(3);
    }

    fn stop_recorder(&mut self) {
        self.shared.quit.store(true, Ordering::Relaxed);
        let Some(t) = self.thread.take() else { return };
        // A thread that hangs in the graphics driver never ends. A long save of a recording is no hang: it has a beat.
        // But a disk can be gone for ever. Then the next start of the program saves the recording.
        let (mut beat, mut at, start) = (0, std::time::Instant::now(), std::time::Instant::now());
        while !t.is_finished() {
            let now = self.shared.beat.load(Ordering::Relaxed);
            if now != beat && start.elapsed() < LAST_SAVE {
                (beat, at) = (now, std::time::Instant::now());
            } else if at.elapsed().as_secs() >= 5 || start.elapsed() >= LAST_SAVE {
                self.stuck.threads.push(t);
                return crate::log::fault(format!("The recorder does not end, last step \"{}\"", crate::log::last_step().trim()));
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// Take the keys in the bits of `which`. The number of a key is its place + 1.
    unsafe fn register_keys(&mut self, which: u32) {
        for (i, k) in self.settings.keys().iter().enumerate().filter(|k| which >> k.0 & 1 == 1) {
            let ok = k.is_mouse() || RegisterHotKey(self.hwnd, i as i32 + 1, HOT_KEY_MODIFIERS(k.mods) | MOD_NOREPEAT, k.vk).is_ok();
            if !ok {
                crate::log::note(format!("Another program has the key {}", k.name()));
            }
            self.keys_bad = self.keys_bad & !(1 << i) | (!ok as u32) << i;
        }
    }

    unsafe fn register_record(&mut self) {
        self.record_bad = self.settings.record().map_or(false, |k| {
            !k.is_mouse() && RegisterHotKey(self.hwnd, RECORD as i32, HOT_KEY_MODIFIERS(k.mods) | MOD_NOREPEAT, k.vk).is_err()
        });
    }

    /// Tell which key does not work.
    fn key_alarm(&self) {
        if let Some(k) = self.settings.keys().get(self.keys_bad.trailing_zeros() as usize) {
            popup("hotkey", Some(k.name().as_ref()));
        }
    }

    unsafe fn tray(&mut self, action: NOTIFY_ICON_MESSAGE) {
        let recording = !self.rests() && self.shared.state.load(Ordering::Relaxed) == STATE_RECORDING;
        let mark = if self.flash || self.filming() {
            Mark::Saved
        } else if recording {
            Mark::On
        } else if self.rests() {
            Mark::Paused
        } else {
            Mark::Off
        };
        if self.icon_mark != Some(mark) {
            let old = self.icon;
            self.icon = load_icon(mark, GetSystemMetrics(SM_CXSMICON));
            self.icon_mark = Some(mark);
            if !old.is_invalid() {
                let _ = DestroyIcon(old);
            }
        }
        let mut tip = match self.settings.record().filter(|_| self.filming()) {
            Some(k) => format!("OpenClip: recording. {} stops it.", k.name()),
            None if self.filming() => "OpenClip: recording.".to_string(),
            None if self.rest.on && !self.paused => "OpenClip: waits for a game.".to_string(),
            None => format!(
                "OpenClip: {}. {} saves a clip.",
                if recording { "replay on" } else if self.paused { "paused" } else { "replay off" },
                self.settings.hotkey_name()
            ),
        };
        if !self.last_saved.is_empty() {
            tip.push_str(&format!(" Last clip: {}", self.last_saved));
        }
        // This runs every 2 s. The call goes to Explorer, so send only what is new.
        let new = Some((mark, tip.clone()));
        if action == NIM_MODIFY && self.sent == new {
            return;
        }
        let mut d = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: self.icon,
            ..Default::default()
        };
        for (i, c) in tip.encode_utf16().take(127).enumerate() {
            d.szTip[i] = c;
        }
        self.sent = new.filter(|_| Shell_NotifyIconW(action, &d).as_bool());
    }

    /// The menu is its own process, like the popups. So the recorder needs no drawing code in RAM.
    unsafe fn menu(&mut self) {
        // The menu must get the keyboard, and it closes when the user clicks somewhere else.
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        again(&["--tray".as_ref()]);
    }

    unsafe fn open(&self, target: &std::path::Path) {
        let t = wide_path(&target);
        ShellExecuteW(self.hwnd, w!("open"), PCWSTR(t.as_ptr()), None, None, SW_SHOWNORMAL);
    }

    unsafe fn command(&mut self, cmd: usize) {
        match cmd {
            CMD_SAVE => self.save(0),
            CMD_FOLDER => {
                let _ = std::fs::create_dir_all(&self.settings.folder);
                self.open(&self.settings.folder);
            }
            CMD_SETTINGS => {
                // The window is its own process. It is gone when the user closes it.
                again(&["--ui".as_ref()]);
            }
            CMD_PAUSE => self.pause(),
            CMD_RECORD => self.film(),
            CMD_COVER => {
                self.no_cover.clear();
                self.tell_discord();
            }
            CMD_QUIT => {
                // The icon goes at once: the recorder may need a moment to finish a clip.
                self.tray(NIM_DELETE);
                // The window is its own process. "Quit" means the whole program.
                if let Ok(h) = FindWindowW(UI_CLASS, None) {
                    let _ = PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                let _ = DestroyWindow(self.hwnd);
            }
            _ => {}
        }
    }

    /// Read `openclip.ini` again. Start the recorder again only when a recorder setting changed.
    unsafe fn reload(&mut self) {
        let new = Settings::load();
        if new.unread || new == self.settings {
            return;
        }
        // Now the recorder may run. The rest of this function finds it paused, as it is.
        let first = std::mem::take(&mut self.unread) && self.paused;
        let old = std::mem::replace(&mut self.settings, new);
        if old.log && !self.settings.log {
            crate::log::note("The user turned the log off");
        }
        crate::log::set(self.settings.log);
        if self.settings.log && !old.log {
            crate::log::begin("The user turned the log on", &self.settings);
        } else {
            crate::log::changes(&old, &self.settings);
        }
        let names = |s: &Settings| s.keys().iter().map(|k| (k.vk, k.mods)).collect::<Vec<_>>();
        if old.screen != self.settings.screen {
            self.find_screen();
        }
        if names(&old) != names(&self.settings) {
            for i in 0..old.keys().len() {
                let _ = UnregisterHotKey(self.hwnd, i as i32 + 1);
            }
            self.keys_bad = 0;
            self.register_keys(u32::MAX);
            self.watch_mouse();
            self.key_alarm();
        }
        if old.record() != self.settings.record() {
            let _ = UnregisterHotKey(self.hwnd, RECORD as i32);
            self.register_record();
            self.watch_mouse();
        }
        self.shared.mic_volume.store(self.settings.mic_volume, Ordering::Relaxed);
        self.watch.set_own(&self.settings.games);
        *self.shared.name.lock().unwrap() = self.naming();
        if old.restarts(&self.settings) && !self.rests() {
            if self.filming() {
                // The recording must not end now. The new settings start after it.
                self.later = true;
            } else {
                self.stop_recorder();
                self.start_recorder();
            }
        }
        self.watch.see();
        self.aim(true);
        // The user turned it on: at once, so they see what it does.
        self.follow_game(if self.settings.while_game && !old.while_game { Duration::ZERO } else { self.keep() });
        self.tell_discord();
        if first {
            self.pause();
        }
        self.tray(NIM_MODIFY);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if APP.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let app = &mut *APP;
    match msg {
        WM_HOTKEY if wp.0 == RECORD => app.film(),
        film::WM_APP_FILM => app.film_event(wp.0),
        WM_HOTKEY => app.save(wp.0.wrapping_sub(1)),
        WM_APP_TRAY => match lp.0 as u32 {
            WM_RBUTTONUP | WM_CONTEXTMENU => app.menu(),
            WM_LBUTTONUP | WM_LBUTTONDBLCLK => app.command(CMD_SETTINGS),
            _ => {}
        },
        WM_APP_SAVED => {
            // Two clips can be complete at the same moment. Each message has its own result.
            let Some(clip) = recorder::RESULTS.lock().unwrap().pop_front() else { return LRESULT(0) };
            tell(clip.is_some() as usize);
            if clip.is_some() {
                let t = windows::Win32::System::SystemInformation::GetLocalTime();
                app.last_saved = format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond);
                // The icon is a full disc for a moment: the clip is on the disk.
                app.flash = true;
                SetTimer(hwnd, TIMER_FLASH, 1500, None);
                app.tidy();
            }
            app.tray(NIM_MODIFY);
            // The popup process also plays the sound.
            if app.settings.popup || app.settings.sound {
                match clip {
                    Some(p) => popup("saved", Some(p.as_os_str())),
                    None if app.shared.state.load(Ordering::Relaxed) == recorder::STATE_ERROR => popup("stopped", None),
                    None => popup("failed", None),
                }
            }
        }
        WM_APP_RELOAD => app.reload(),
        WM_APP_PAUSE => app.pause(),
        WM_APP_COMMAND => app.command(wp.0),
        WM_APP_STATUS if app.paused => return LRESULT(PAUSED),
        WM_APP_STATUS if app.rest.on => return LRESULT(WAITS),
        WM_APP_STATUS => return LRESULT(1 + app.shared.state.load(Ordering::Relaxed) as isize),
        WM_APP_INFO => {
            let v = match wp.0 {
                1 => app.shared.filled.load(Ordering::Relaxed),
                2 => app.keys_bad,
                3 => app.shared.size.load(Ordering::Relaxed),
                4 => {
                    let t = app.stats();
                    let d = windows::Win32::System::DataExchange::COPYDATASTRUCT { dwData: DATA_STATS, cbData: t.len() as u32, lpData: t.as_ptr() as *mut _ };
                    // The window can hang. The recorder must not wait for it.
                    SendMessageTimeoutW(HWND(lp.0 as *mut _), WM_COPYDATA, WPARAM(hwnd.0 as usize), LPARAM(&d as *const _ as isize), SMTO_ABORTIFHUNG, 200, None);
                    0
                }
                // One more already, or 0. A recording that starts just now counts too.
                5 => return LRESULT(app.shared.film_ms.load(Ordering::Relaxed).max(app.filming() as u32) as isize),
                6 => app.record_bad as u32,
                _ => return LRESULT(0),
            };
            return LRESULT(v as isize + 1);
        }
        WM_APP_SAVE => app.save(0),
        // A screen is new, gone or turned.
        WM_DISPLAYCHANGE => {
            let all: Vec<String> = crate::screens::list().iter().map(|s| format!("{}: {} x {}, {} Hz", s.number(), s.at.2, s.at.3, s.hz)).collect();
            crate::log::note(format!("The screens changed. {}", all.join("; ")));
            app.find_screen();
            app.aim(false);
        }
        WM_TIMER if wp.0 == TIMER_UPDATE => {
            SetTimer(hwnd, TIMER_UPDATE, 24 * 3600 * 1000, None);
            if app.settings.updates {
                // Its own process: the recorder needs no network code in RAM.
                crate::ui::open_window(&["--update".to_string()]);
            }
        }
        WM_TIMER if wp.0 == TIMER_FRONT => {
            let _ = KillTimer(hwnd, TIMER_FRONT);
            app.watch.see();
            app.aim(true);
            app.follow_game(app.keep());
            app.tell_discord();
        }
        WM_TIMER => {
            if wp.0 == TIMER_FLASH {
                app.flash = false;
                let _ = KillTimer(hwnd, TIMER_FLASH);
            } else {
                if app.unread {
                    app.reload();
                }
                app.look();
                // The other program may be gone now.
                let bad = app.keys_bad;
                app.register_keys(bad);
                let was = app.record_bad;
                if was {
                    app.register_record();
                }
                if app.keys_bad != bad || app.record_bad != was {
                    tell(3);
                }
                app.check();
                app.listen();
            }
            app.tray(NIM_MODIFY);
        }
        WM_POWERBROADCAST => {
            match wp.0 as u32 {
                PBT_APMSUSPEND => crate::log::note("The PC goes to sleep"),
                PBT_APMRESUMEAUTOMATIC => crate::log::note("The PC is awake again"),
                _ => {}
            }
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        // Windows shuts down. A recording that is too long for the rest of the time is completed at the next start.
        WM_ENDSESSION if wp.0 != 0 => {
            crate::log::note("Windows ends");
            app.stop_recorder();
            recorder::wait_for_saves(std::time::Duration::from_secs(4));
            // Windows can stop this process as soon as this returns.
            crate::log::finish(std::time::Duration::from_secs(1));
        }
        WM_DESTROY => {
            app.tray(NIM_DELETE);
            app.stop_recorder();
            recorder::wait_for_saves(LAST_SAVE);
            crate::log::note("OpenClip ends");
            PostQuitMessage(0);
        }
        _ => {
            // Explorer started again: put the icon back.
            if msg == app.taskbar_created {
                app.tray(NIM_ADD);
            }
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
    }
    LRESULT(0)
}

/// After a crash the recorder starts again as a new process. Not in the first minute: a program that
/// crashes at each start must not start for ever.
fn start_again() {
    if crate::START.get().map_or(false, |t| t.elapsed().as_secs() > 60) {
        again(&["--again".as_ref()]);
    }
}

unsafe extern "system" fn crashed(e: *const windows::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
    // First the new start: after a crash the log can fail too.
    start_again();
    crate::log::crash_in(e);
    1 // End the process without the window of Windows.
}

/// Windows tells that another window is in front, or that the user moved one.
unsafe extern "system" fn front_changed(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    if !APP.is_null() {
        // A new change starts the second again, so a quick pass through windows does nothing.
        SetTimer((*APP).hwnd, TIMER_FRONT, 1000, None);
    }
}

/// So long the program waits at its end for a clip that goes to a slow disk.
pub const LAST_SAVE: std::time::Duration = std::time::Duration::from_secs(120);

/// The options: `--again` = the program before this one crashed, or with `--sound`, it got no sound device any more, or
/// with `--stuck`, its recorder hung and kept the screen. `--paused` = it was paused before an update.
/// `--film` = the user makes a recording.
pub fn run(args: &[String]) {
    let [again, paused, sound, stuck, film] = ["--again", "--paused", "--sound", "--stuck", "--film"].map(|o| args.iter().any(|a| a == o));
    // The code of the graphics driver runs in this process too. Its faults come to `crashed`.
    std::panic::set_hook(Box::new(|e| {
        eprintln!("{e}");
        start_again();
        crate::log::crash(&e.to_string());
        std::process::exit(1);
    }));
    unsafe {
        windows::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter(Some(crashed));
        // Only one OpenClip can record at a time.
        let mutex = CreateMutexW(None, true, w!("openclip_single_instance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // After "Quit", the old program needs a moment to end. "Start" must work in that moment too.
            let ends = FindWindowW(WINDOW_CLASS, None).is_err();
            let wait = mutex.as_ref().map_or(WAIT_FAILED, |m| WaitForSingleObject(*m, if ends || again { LAST_SAVE.as_millis() as u32 + 8000 } else { 0 }));
            if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
                return;
            }
        }
        let mut settings = Settings::load();
        // Another program can have the file open for a moment.
        for _ in 0..20 {
            if !settings.unread {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            settings = Settings::load();
        }
        let unread = settings.unread && !paused;
        let paused = paused || unread;
        if !Settings::path().exists() {
            let _ = settings.save();
        }
        let instance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance, lpszClassName: WINDOW_CLASS, ..Default::default() };
        RegisterClassW(&class);
        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), WINDOW_CLASS, w!("OpenClip"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, instance, None)
        else {
            return;
        };
        let app = Box::new(App {
            hwnd,
            settings,
            shared: Shared::new(),
            thread: None,
            icon: HICON::default(),
            icon_mark: None,
            sent: None,
            flash: false,
            paused,
            rest: Rest::default(),
            keys_bad: 0,
            record_bad: false,
            film_asked: false,
            later: false,
            unread,
            guard: Default::default(),
            deaf: Deaf::new(sound),
            stuck: Stuck { again: stuck, ..Default::default() },
            last_saved: String::new(),
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            watch: Default::default(),
            follow: Default::default(),
            chosen: None,
            screen_now: String::new(),
            sized: None,
            sized_for: 0,
            mouse: None,
            discord: None,
            playing: None,
            no_cover: vec![],
            noted: None,
            counted: (std::time::Instant::now(), 0, 0),
        });
        APP = Box::into_raw(app);
        let app = &mut *APP;
        crate::log::begin(if sound { "OpenClip starts again to get the sound back" } else if stuck { "OpenClip starts again to get the screen back" } else if again { "OpenClip starts again after a crash" } else if paused { "OpenClip starts and stays paused" } else { "OpenClip starts" }, &app.settings);
        if unread {
            crate::log::fault("The settings cannot be read, so nothing is recorded until they can");
        }
        app.watch.set_own(&app.settings.games);
        app.find_screen();
        let main = || crate::screens::list().into_iter().find(|s| (s.at.0, s.at.1) == (0, 0)).map(|s| s.name);
        app.screen_now = app.chosen.clone().or_else(main).unwrap_or_default();
        app.shared.film.store(film, Ordering::Relaxed);
        if !paused {
            app.begin();
        }
        app.tray(NIM_ADD);
        app.register_keys(u32::MAX);
        app.register_record();
        app.watch_mouse();
        // Also when the recorder does not start now.
        app.shared.notify.store(app.hwnd.0 as isize, Ordering::Relaxed);
        film::rescue_later(app.settings.folder.clone(), app.naming(), app.shared.clone());
        if app.keys_bad != 0 {
            app.key_alarm();
        } else if again && !app.rest.on {
            popup("again", None);
        } else if app.settings.popup && !again && !paused {
            popup(if app.rest.on { "waits" } else { "ready" }, None);
        }
        // The icon follows the recorder state.
        // These cost nothing while nothing changes. Not one range: it would also tell each click.
        for e in [EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MOVESIZEEND] {
            SetWinEventHook(e, e, None, Some(front_changed), 0, 0, WINEVENT_OUTOFCONTEXT);
        }
        SetTimer(hwnd, TIMER_STATE, 2000, None);
        SetTimer(hwnd, TIMER_UPDATE, 60_000, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
        // The normal end of a process waits for the graphics driver, and a thread that hangs in it can have its locks.
        if app.stuck.any() {
            crate::log::finish(Duration::from_secs(1));
            let _ = TerminateProcess(GetCurrentProcess(), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sound is away: the helper comes after 2 minutes, then more and more rarely.
    #[test]
    fn sound_stays_away() {
        let t = Instant::now();
        let at = |s: u64| t + std::time::Duration::from_secs(s);
        let mut d = Deaf::new(false);
        // The start: no device yet, then both.
        assert!(!d.due(3, false, at(0)) && !d.due(3, false, at(14)) && !d.due(0, true, at(16)));
        assert!(!d.due(3, true, at(1000)) && !d.due(3, true, at(1119)) && d.due(3, true, at(1120)));
        assert!(d.helps(1) && d.helps(2) && d.helps(3) && !d.helps(0) && !d.helps(101) && !d.helps(0xc0000005) && !d.helps(u32::MAX));
        // A microphone that is not there. When the desktop sound goes too, the time starts from zero.
        assert!(!d.due(0, true, at(2000)) && !d.due(2, true, at(2010)) && d.due(2, true, at(2130)));
        assert!(!d.helps(1) && d.helps(2));
        d.next = 100_000;
        assert!(!d.due(2, true, at(9000)) && !d.due(3, true, at(9002)) && d.due(3, true, at(9122)));
        // A program that started for this reason waits longer, until the sound worked in it.
        let mut d = Deaf::new(true);
        assert!(!d.due(0, false, at(0)) && !d.due(3, false, at(2)) && !d.due(3, false, at(1800)) && d.due(3, false, at(1802)));
        assert!(!d.due(0, true, at(1900)) && !d.due(1, true, at(1902)) && d.due(1, true, at(2022)));
    }

    /// A thread hangs and no other one records: a new process after 10 s, but not soon after a start.
    #[test]
    fn a_stuck_thread_needs_a_new_process() {
        let (t, s) = (Instant::now(), Duration::from_secs);
        // The program runs since 1000 s.
        let mut k = Stuck::default();
        let mut due = |at: u64, hangs, records| k.due(hangs, records, s(1000 + at), t + s(at));
        // An error without a thread that hangs is no reason: the screen is off or locked.
        assert!(!due(0, false, false) && !due(500, false, false));
        assert!(!due(502, true, false) && !due(511, true, false) && due(512, true, false));
        // The next thread records, also on another screen. Later it gets no screen.
        assert!(!due(514, true, true) && !due(900, true, false) && !due(908, true, false) && due(910, true, false));
        // The call came back.
        assert!(!due(912, false, false) && !due(914, true, false));
        for (again, first) in [(false, 60), (true, 600)] {
            let mut k = Stuck { again, ..Default::default() };
            assert!(!k.due(true, false, s(8), t + s(8)) && !k.due(true, false, s(first - 1), t + s(first - 1)) && k.due(true, false, s(first), t + s(first)));
        }
        // Only threads that still run count.
        let (tell, wait) = std::sync::mpsc::channel::<()>();
        let mut k = Stuck { threads: vec![crate::go(|| ()), crate::go(move || _ = wait.recv())], ..Default::default() };
        assert!(k.any());
        drop(tell);
        while k.any() {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(k.threads.is_empty());
    }

    /// Windows must read the same parts from the line that we put in.
    #[test]
    fn rests_without_a_game() {
        let (mut r, start, keep) = (Rest::default(), Instant::now(), Duration::from_secs(30));
        // Seconds, does a game run? The answer: the recorder starts or stops, and it is off after that.
        let mut go = |t: u64, game: bool| (r.turns(game, keep, start + Duration::from_secs(t)), r.on);
        assert_eq!([go(0, true), go(10, true)], [(false, false); 2]);
        // The game ends. A clip of its last seconds is still possible.
        assert_eq!([go(12, false), go(41, false)], [(false, false); 2]);
        // A new window of the game: the time starts again.
        assert_eq!([go(41, true), go(50, false), go(79, false)], [(false, false); 3]);
        assert_eq!([go(80, false), go(500, false)], [(true, true), (false, true)]);
        // The next game: at once, and only one time.
        assert_eq!([go(502, true), go(504, true)], [(true, false), (false, false)]);
        // The user turns the switch on without a game: at once.
        assert!(r.turns(false, Duration::ZERO, start + Duration::from_secs(600)) && r.on);
    }

    #[test]
    fn command_lines() {
        let args = ["--cover", "", "A \"B\" c", "C:\\a b\\", "C:\\", "\\\\", "x\\\"y\\\\\"", "é 日本 🎮", "plain"];
        let line = command_line("C:\\my dir\\openclip.exe".as_ref(), &args.map(|a| a.as_ref()));
        let mut n = 0;
        let got: Vec<String> = unsafe {
            let p = CommandLineToArgvW(PCWSTR(line.as_ptr()), &mut n);
            std::slice::from_raw_parts(p, n as usize).iter().map(|a| a.to_string().unwrap()).collect()
        };
        assert_eq!(got[0], "C:\\my dir\\openclip.exe");
        assert_eq!(got[1..], args);
        let end = |a: &[&std::ffi::OsStr]| unsafe {
            let p = start("C:\\Windows\\System32\\where.exe".as_ref(), a).unwrap();
            WaitForSingleObject(p, 10_000);
            let mut code = 0;
            windows::Win32::System::Threading::GetExitCodeProcess(p, &mut code).unwrap();
            code
        };
        assert_eq!(end(&["/Q".as_ref(), "cmd.exe".as_ref()]), 0);
        assert_eq!(end(&["/Q".as_ref(), "no such file".as_ref()]), 1);
        assert!(start("C:\\no such file.exe".as_ref(), &[]).is_err());
    }

    /// Measurement: what it costs to send the icon and its text to Explorer. An icon is in the tray for a moment.
    #[test]
    #[ignore]
    fn tray_call_cost() {
        unsafe {
            let hwnd = CreateWindowExW(Default::default(), w!("STATIC"), w!(""), Default::default(), 0, 0, 0, 0, HWND_MESSAGE, None, None, None).unwrap();
            let mut d = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: WM_APP_TRAY,
                hIcon: load_icon(Mark::Off, 16),
                ..Default::default()
            };
            d.szTip[0] = b'x' as u16;
            assert!(Shell_NotifyIconW(NIM_ADD, &d).as_bool());
            let cyc = || {
                let mut c = 0u64;
                crate::recorder::QueryThreadCycleTime(windows::Win32::System::Threading::GetCurrentThread(), &mut c);
                c
            };
            let (mut call, mut look, mut watch) = (0, 0, crate::games::Watch::default());
            for i in 0..22 {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let c = cyc();
                let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
                let c2 = cyc();
                watch.look(15);
                // The first ones load code, and an unknown program gets more looks after 2 and 5 s.
                if i >= 12 {
                    call += c2 - c;
                    look += cyc() - c2;
                }
            }
            let _ = Shell_NotifyIconW(NIM_DELETE, &d);
            let _ = DestroyWindow(hwnd);
            println!("send the icon: {} thousand cycles, look at the window in front: {}", call / 10_000, look / 10_000);
        }
    }
}
