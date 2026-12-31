//! Settings. They are in the text file `openclip.ini` next to the program file.
//! No registry and no hidden folder: the program is portable.

use crate::num::Within;
use std::path::PathBuf;
use windows::Win32::Foundation::SYSTEMTIME;

/// The parts of a clip name that the program fills in, in their order.
pub const TOKENS: [&str; 3] = ["{game}", "{date}", "{time}"];
pub const NAME: &str = "{game} {date} {time}";

/// The parts of a pattern: the user's own text, then which of `TOKENS` are on.
pub fn name_parts(pattern: &str) -> (String, [bool; 3]) {
    let text = TOKENS.iter().fold(pattern.to_string(), |t, k| t.replace(k, " "));
    (text.split_whitespace().collect::<Vec<_>>().join(" "), TOKENS.map(|t| pattern.contains(t)))
}

/// The pattern for these parts. The own text is first.
pub fn name_pattern(text: &str, on: [bool; 3]) -> String {
    let mut v = vec![file_name(text)];
    v.extend(TOKENS.iter().zip(on).filter(|t| t.1).map(|t| t.0.to_string()));
    v.retain(|t| !t.is_empty());
    v.join(" ")
}

/// The forms of the date in clip names: the text in the settings file and the example in the window.
pub const DATES: [&str; 4] = ["2026-12-22", "22-12-2026", "12-22-2026", "20261222"];
/// The corners for the popup.
pub const CORNERS: [&str; 4] = ["Top right", "Top left", "Bottom right", "Bottom left"];

/// A length that the user typed, in seconds: "45", "45 s", "1:30", "2 min" or "1.5 min".
pub fn parse_length(t: &str) -> Option<u32> {
    let t = t.trim().to_lowercase().replace(',', ".");
    let s = if let Some((m, s)) = t.split_once(':') {
        let s = s.trim().parse::<u32>().ok().filter(|s| *s < 60)?;
        (m.trim().parse::<u32>().ok()? as f64) * 60.0 + s as f64
    } else {
        let n = t.trim_end_matches(|c: char| c.is_alphabetic()).trim_end();
        let unit = t[n.len()..].trim();
        let k = if unit.is_empty() || unit.starts_with('s') { 1.0 } else if unit.starts_with('m') { 60.0 } else { return None };
        crate::num::read(n)? * k
    };
    // Too short or too long: the nearest length that is possible.
    (s >= 0.0).then(|| s.within(5.0, 600.0).round() as u32)
}

/// The stops of the slider for the clip length: small steps for short clips, large ones for long clips.
pub fn stops() -> Vec<u32> {
    (5..60).step_by(5).chain((60..120).step_by(15)).chain((120..300).step_by(30)).chain((300..=600).step_by(60)).collect()
}

/// The place of a value on a slider with these stops, from 0 to 1.
pub fn stop_place(s: &[u32], value: u32) -> f32 {
    let i = s.iter().rposition(|v| *v <= value).unwrap_or(0);
    let more = s.get(i + 1).map_or(0.0, |n| value.saturating_sub(s[i]) as f32 / (n - s[i]) as f32);
    (i as f32 + more) / (s.len() - 1) as f32
}

/// The stops of the slider for the bitrate, in Mbit/s.
pub const RATES: [u32; 27] = [1, 2, 3, 4, 5, 6, 8, 10, 12, 15, 18, 20, 25, 30, 35, 40, 45, 50, 60, 70, 80, 90, 100, 120, 140, 170, 200];

/// The bitrate in Mbit/s that fits a size, a frame rate and a quality of 1 to 100.
/// Quality 70 with 1920x1080 and 60 fps gives 12.
fn rate_of(screen: (u32, u32), height: u32, fps: u32, quality: u32) -> u32 {
    let (w, h) = (screen.0.max(1) as f64, screen.1.max(1) as f64);
    let q = quality.clamp(1, 100) as f64 / 100.0;
    // A clip is never larger than the screen.
    let small = if height == 0 { 1.0 } else { (height as f64 / h).min(1.0) };
    let bits_per_pixel = 0.2 * q * q;
    ((w * h * small * small * fps as f64 * bits_per_pixel / 1e6).round() as u32).clamp(1, RATES[RATES.len() - 1])
}

/// The same for the main screen.
pub fn good_rate(height: u32, fps: u32, quality: u32) -> u32 {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    let screen = unsafe { (GetSystemMetrics(SM_CXSCREEN).max(0) as u32, GetSystemMetrics(SM_CYSCREEN).max(0) as u32) };
    rate_of(screen, height, fps, quality)
}

/// Recorder presets: name, height, frame rate, quality (see `good_rate`). A height of 0 is the height of the screen.
pub const PRESETS: [(u32, &str, u32, u32, u32); 4] = [(0, "Light", 720, 30, 60), (1, "Balanced", 1080, 60, 60), (2, "High", 0, 60, 70), (3, "Max", 0, 120, 90)];

/// A text that Windows takes as a file name.
pub fn file_name(t: &str) -> String {
    let t: String = t.chars().filter(|c| !"\\/:*?\"<>|".contains(*c) && !c.is_control()).collect();
    t.split_whitespace().collect::<Vec<_>>().join(" ").trim_end_matches('.').chars().take(150).collect()
}

/// The name of a new clip, without the ending.
/// `date` is a number in `DATES`.
pub fn clip_name(pattern: &str, game: Option<&str>, t: SYSTEMTIME, date: u32) -> String {
    let (y, m, d) = (t.wYear, t.wMonth, t.wDay);
    let date = match date {
        1 => format!("{d:02}-{m:02}-{y:04}"),
        2 => format!("{m:02}-{d:02}-{y:04}"),
        3 => format!("{y:04}{m:02}{d:02}"),
        _ => format!("{y:04}-{m:02}-{d:02}"),
    };
    let time = format!("{:02}-{:02}-{:02}", t.wHour, t.wMinute, t.wSecond);
    let n = file_name(&pattern.replace("{game}", game.unwrap_or(crate::games::DESKTOP)).replace("{date}", &date).replace("{time}", &time));
    if n.is_empty() { format!("OpenClip {date} {time}") } else { n }
}

/// The Videos folder of this user. It can be on another drive.
fn videos() -> PathBuf {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) {
            let t = p.to_string();
            CoTaskMemFree(Some(p.0 as *const _));
            if let Ok(t) = t {
                return t.into();
            }
        }
    }
    PathBuf::from(std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into())).join("Videos")
}

/// A key that saves a clip, and the length of that clip.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Key {
    pub vk: u32,
    pub mods: u32,
    pub seconds: u32,
}

/// More keys than this do not fit the settings and nobody can remember them.
pub const KEYS: usize = 4;

impl Key {
    /// The middle button or a side button of the mouse.
    pub fn is_mouse(&self) -> bool {
        (4..=6).contains(&self.vk)
    }

    /// The key as text, for example "Ctrl+Shift+F8".
    pub fn name(&self) -> String {
        let mut t = String::new();
        for (bit, name) in [(2, "Ctrl+"), (1, "Alt+"), (4, "Shift+"), (8, "Win+")] {
            if self.mods & bit != 0 {
                t.push_str(name);
            }
        }
        match self.vk {
            0x70..=0x87 => t.push_str(&format!("F{}", self.vk - 0x6f)),
            0x30..=0x39 | 0x41..=0x5a => t.push(self.vk as u8 as char),
            4..=6 => t.push_str(&format!("Mouse {}", self.vk - 1)),
            v => t.push_str(&format!("key {v}")),
        }
        t
    }
}

#[derive(Clone, PartialEq)]
pub struct Settings {
    /// The first key and its length. The buttons "Save clip" use this length.
    pub clip_seconds: u32,
    pub fps: u32,
    /// Output height in pixels. 0 = the height of the screen.
    pub height: u32,
    /// The mean for full motion, in Mbit/s. Higher is a better picture and a larger buffer.
    pub bitrate: u32,
    /// The name of the video encoder. Empty = automatic. See `encoder::names`.
    pub encoder: String,
    /// The video format of the clips: a number in `codec::ALL`, or `codec::AUTO` until the user chooses one.
    pub format: u32,
    /// Windows virtual key code. 0x77 is F8.
    pub hotkey_vk: u32,
    /// 1 = Alt, 2 = Ctrl, 4 = Shift, 8 = Win. Add the numbers.
    pub hotkey_mods: u32,
    /// The other keys, each with its own length.
    pub more: Vec<Key>,
    /// The key that starts and stops a recording. 0 = no key.
    pub record_vk: u32,
    pub record_mods: u32,
    /// Move the oldest clips to the recycle bin when all clips need more than this, in GB. 0 = never.
    pub limit_gb: u32,
    pub folder: PathBuf,
    pub desktop_audio: bool,
    pub mic: bool,
    /// The ids of the devices. Empty = the default one of Windows.
    pub sound_device: String,
    pub mic_device: String,
    /// Only the sound of `programs`: the path and the name of each one. Without a program it is automatic.
    pub by_hand: bool,
    pub programs: Vec<(String, String)>,
    /// The id of the screen to record. Empty = automatic.
    pub screen: String,
    /// A game in 4:3 fills the clip, as it fills the screen. Else it gets black bars.
    pub stretch: bool,
    /// Record only the game, not the other windows.
    pub only_game: bool,
    /// Record only while a game runs. Without one, the recorder is off.
    pub while_game: bool,
    /// Keep the replay in a temporary file, not in RAM.
    pub disk: bool,
    /// Loudness of the microphone in new clips, 0 to 200 percent.
    pub mic_volume: u32,
    /// Show a popup in the screen corner after a save.
    pub popup: bool,
    /// Where the popup is: a number in `CORNERS`.
    pub corner: u32,
    /// Play a short sound when a clip is saved or not saved.
    pub sound: bool,
    /// Sound of the clip viewer, 0 to 100. Not for the recorder.
    pub volume: u32,
    /// Order of the library. See `SORTS` in `ui.rs`.
    pub sort: u32,
    /// Pattern for the names of new clips. See `clip_name`.
    pub name: String,
    /// The form of the date in these names: a number in `DATES`.
    pub date: u32,
    /// Put new clips into one folder for each game.
    pub folders: bool,
    /// Show the game in the Discord status.
    pub discord: bool,
    /// The editor shows the column with all clips.
    pub column: bool,
    /// The largest file that Discord takes, in MB. See `share::LIMITS`.
    pub discord_mb: u32,
    /// Ask GitHub for a new version, once per day.
    pub updates: bool,
    /// Write what happens to `openclip-log.txt`. See log.rs.
    pub log: bool,
    /// The new version that a popup told about.
    pub told: String,
    /// Games that the user added: the program and the name.
    pub games: Vec<(String, String)>,
    /// The file is there, but nobody could read it. These are the defaults, and they must not replace it.
    pub unread: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            clip_seconds: 30,
            fps: 60,
            height: 0,
            bitrate: good_rate(0, 60, 70),
            encoder: String::new(),
            format: crate::codec::AUTO,
            hotkey_vk: 0x77,
            hotkey_mods: 0,
            more: vec![],
            record_vk: 0x77,
            record_mods: 2,
            limit_gb: 0,
            folder: videos().join("OpenClip"),
            desktop_audio: true,
            mic: false,
            sound_device: String::new(),
            mic_device: String::new(),
            by_hand: false,
            programs: vec![],
            screen: String::new(),
            stretch: false,
            only_game: false,
            while_game: false,
            disk: false,
            mic_volume: 100,
            popup: true,
            corner: 0,
            sound: true,
            volume: 80,
            sort: 0,
            name: NAME.into(),
            date: 0,
            folders: false,
            discord: false,
            column: true,
            discord_mb: 20,
            updates: true,
            log: true,
            told: String::new(),
            games: vec![],
            unread: false,
        }
    }
}

/// Another process can read the file at any time. It must see the old text or the new one, never a part.
pub fn write_whole(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let new = path.with_extension(format!("{}.new", std::process::id()));
    // After a power cut the name must not be there without the text.
    let mut r = std::fs::File::create(&new).and_then(|mut f| f.write_all(text.as_bytes()).and_then(|_| f.sync_all()));
    if r.is_ok() {
        // Another program can hold the old file for a moment. After an error the old text stays.
        for i in 0..10 {
            r = std::fs::rename(&new, path);
            if r.is_ok() {
                return r;
            }
            std::thread::sleep(std::time::Duration::from_millis(5 * i));
        }
    }
    let _ = std::fs::remove_file(&new);
    r
}

/// The text of a file that the user can change with any editor: UTF-8, UTF-16 or the old code page of Windows.
pub fn read_text(path: &std::path::Path) -> std::io::Result<String> {
    let mut r = std::fs::read(path);
    for _ in 0..10 {
        if r.as_ref().map_or_else(|e| e.kind() == std::io::ErrorKind::NotFound, |_| true) || path.is_dir() {
            break;
        }
        // Another program can hold the file for a moment.
        std::thread::sleep(std::time::Duration::from_millis(20));
        r = std::fs::read(path);
    }
    let d = r?;
    let words = |of: fn([u8; 2]) -> u16| String::from_utf16_lossy(&d[2..].chunks_exact(2).map(|c| of([c[0], c[1]])).collect::<Vec<_>>());
    Ok(match &d[..] {
        [0xff, 0xfe, ..] => words(u16::from_le_bytes),
        [0xfe, 0xff, ..] => words(u16::from_be_bytes),
        _ => {
            let d = d.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&d);
            std::str::from_utf8(d).map_or_else(|_| code_page(d), |t| t.to_string())
        }
    })
}

fn code_page(d: &[u8]) -> String {
    use windows::Win32::Globalization::{MultiByteToWideChar, CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};
    // One byte is never more than one unit.
    let mut v = vec![0u16; d.len()];
    let n = unsafe { MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), d, Some(&mut v)) };
    String::from_utf16_lossy(&v[..n.max(0) as usize])
}

impl Settings {
    pub fn path() -> PathBuf {
        let exe = crate::app::exe().unwrap_or_else(|_| PathBuf::from("openclip.exe"));
        exe.with_file_name("openclip.ini")
    }

    /// Read the file. A missing file or a bad value gives the default.
    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    fn load_from(path: &std::path::Path) -> Self {
        let mut s = Settings::default();
        // Up to version 0.3.0 the file had a quality in place of the bitrate.
        let (mut quality, mut rate) = (70, None);
        let text = match read_text(path) {
            Ok(text) => text,
            Err(e) => {
                // A first run has no file. An unreadable one may say to keep the log off.
                s.unread = e.kind() != std::io::ErrorKind::NotFound;
                s.log = !s.unread;
                return s;
            }
        };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            let num = v.parse::<u32>().ok();
            let flag = matches!(v, "1" | "true" | "yes" | "on");
            match (k, num) {
                ("clip_seconds", Some(n)) => s.clip_seconds = n,
                ("fps", Some(n)) => s.fps = n,
                ("height", Some(n)) => s.height = n,
                ("quality", Some(n)) => quality = n,
                ("bitrate", Some(n)) => rate = Some(n),
                ("encoder", _) => s.encoder = v.into(),
                ("format", Some(n)) => s.format = n.min(crate::codec::AUTO),
                ("hotkey_vk", Some(n)) => s.hotkey_vk = n,
                ("hotkey_mods", Some(n)) => s.hotkey_mods = n,
                ("key", _) => {
                    let n: Vec<u32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                    if let ([seconds, vk @ 1..=0xfe, mods], true) = (&n[..], s.more.len() + 1 < KEYS) {
                        s.more.push(Key { vk: *vk, mods: mods & 15, seconds: (*seconds).clamp(5, 600) });
                    }
                }
                ("record_vk", Some(n)) => s.record_vk = if n > 0xfe { 0 } else { n },
                ("record_mods", Some(n)) => s.record_mods = n & 15,
                ("limit_gb", Some(n)) => s.limit_gb = n,
                ("mic_volume", Some(n)) => s.mic_volume = n.min(200),
                ("volume", Some(n)) => s.volume = n.min(100),
                ("sort", Some(n)) => s.sort = n,
                ("folder", _) if !v.is_empty() => s.folder = PathBuf::from(v),
                ("name", _) if !file_name(v).is_empty() => s.name = file_name(v),
                ("column", _) => s.column = flag,
                ("discord_mb", Some(n)) => s.discord_mb = n.clamp(5, 500),
                ("desktop_audio", _) => s.desktop_audio = flag,
                ("mic", _) => s.mic = flag,
                ("sound_device", _) => s.sound_device = v.into(),
                ("mic_device", _) => s.mic_device = v.into(),
                ("sound_by_hand", _) => s.by_hand = flag,
                ("program", _) => {
                    if let Some((path, name)) = v.split_once('|').filter(|g| !g.0.is_empty() && !g.1.is_empty() && s.programs.len() < crate::audio::PROGRAMS) {
                        s.programs.push((path.into(), name.into()));
                    }
                }
                ("screen", _) => s.screen = v.into(),
                ("stretch", _) => s.stretch = flag,
                ("only_game", _) => s.only_game = flag,
                ("while_game", _) => s.while_game = flag,
                ("disk", _) => s.disk = flag,
                ("corner", Some(n)) => s.corner = n.min(3),
                ("date", Some(n)) => s.date = n.min(3),
                ("folders", _) => s.folders = flag,
                ("discord", _) => s.discord = flag,
                ("popup", _) => s.popup = flag,
                ("sound", _) => s.sound = flag,
                ("updates", _) => s.updates = flag,
                ("log", _) => s.log = flag,
                ("told", _) => s.told = v.into(),
                // "|" is not possible in a path.
                ("game", _) => s.games.extend(v.split_once('|').filter(|g| !g.0.is_empty() && !g.1.is_empty()).map(|g| (g.0.into(), g.1.into()))),
                _ => {}
            }
        }
        s.clip_seconds = s.clip_seconds.clamp(5, 600);
        s.fps = s.fps.clamp(10, 240);
        s.bitrate = rate.unwrap_or_else(|| good_rate(s.height, s.fps, quality)).clamp(1, RATES[RATES.len() - 1]);
        s.hotkey_mods &= 15;
        if s.hotkey_vk == 0 || s.hotkey_vk > 0xfe {
            s.hotkey_vk = 0x77;
        }
        // The keys for clips were there first.
        if s.record().map_or(false, |r| s.keys().iter().any(|k| (k.vk, k.mods) == (r.vk, r.mods))) {
            s.record_vk = 0;
        }
        s
    }

    /// Favorite clips: a text file with one path in each line.
    pub fn favorites_path() -> PathBuf {
        Self::path().with_file_name("openclip-favorites.txt")
    }

    pub fn save(&self) -> std::io::Result<()> {
        if self.unread {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let text = format!(
            "clip_seconds={}\r\nfps={}\r\nheight={}\r\nbitrate={}\r\nencoder={}\r\nformat={}\r\nhotkey_vk={}\r\nhotkey_mods={}\r\n{}record_vk={}\r\nrecord_mods={}\r\nlimit_gb={}\r\nfolder={}\r\ndesktop_audio={}\r\nmic={}\r\nmic_volume={}\r\npopup={}\r\nsound={}\r\nvolume={}\r\nsort={}\r\nname={}\r\ncolumn={}\r\ndiscord_mb={}\r\nupdates={}\r\nlog={}\r\ntold={}\r\nscreen={}\r\nsound_device={}\r\nmic_device={}\r\nstretch={}\r\nonly_game={}\r\nwhile_game={}\r\ndisk={}\r\ncorner={}\r\ndate={}\r\nfolders={}\r\ndiscord={}\r\nsound_by_hand={}\r\n{}{}",
            self.clip_seconds,
            self.fps,
            self.height,
            self.bitrate,
            self.encoder,
            self.format,
            self.hotkey_vk,
            self.hotkey_mods,
            self.more.iter().map(|k| format!("key={},{},{}\r\n", k.seconds, k.vk, k.mods)).collect::<String>(),
            self.record_vk,
            self.record_mods,
            self.limit_gb,
            self.folder.display(),
            self.desktop_audio as u32,
            self.mic as u32,
            self.mic_volume,
            self.popup as u32,
            self.sound as u32,
            self.volume,
            self.sort,
            self.name,
            self.column as u32,
            self.discord_mb,
            self.updates as u32,
            self.log as u32,
            self.told,
            self.screen,
            self.sound_device,
            self.mic_device,
            self.stretch as u32,
            self.only_game as u32,
            self.while_game as u32,
            self.disk as u32,
            self.corner,
            self.date,
            self.folders as u32,
            self.discord as u32,
            self.by_hand as u32,
            self.programs.iter().map(|g| format!("program={}|{}\r\n", g.0, g.1)).collect::<String>(),
            self.games.iter().map(|g| format!("game={}|{}\r\n", g.0, g.1)).collect::<String>()
        );
        write_whole(&Self::path(), &text)
    }

    /// All keys. The first is the main key.
    pub fn keys(&self) -> Vec<Key> {
        let first = Key { vk: self.hotkey_vk, mods: self.hotkey_mods, seconds: self.clip_seconds };
        std::iter::once(first).chain(self.more.iter().copied()).collect()
    }

    /// Which sound goes into the clips.
    pub fn wish(&self) -> crate::audio::Wish {
        // Only the name of the file: the folder of some programs changes with each update.
        let file = |p: &str| p.rsplit(['\\', '/']).next().unwrap_or("").to_string();
        crate::audio::Wish {
            desktop: self.desktop_audio.then(|| self.sound_device.clone()),
            programs: if self.by_hand && self.desktop_audio { self.programs.iter().map(|p| (file(&p.0), p.1.clone())).collect() } else { vec![] },
            mic: self.mic.then(|| self.mic_device.clone()),
        }
    }

    /// Does the recorder need a new start for these settings?
    pub fn restarts(&self, new: &Settings) -> bool {
        // The buffer depends only on the longest clip.
        let part = |s: &Settings| (s.fps, (s.height, s.stretch), (s.bitrate, s.format), s.wish(), s.disk, s.only_game, s.unread, s.longest());
        let names = |s: &Settings| [s.folder.clone().into(), s.encoder.clone().into()] as [std::ffi::OsString; 2];
        part(self) != part(new) || names(self) != names(new)
    }

    /// The key that starts and stops a recording. It has no length.
    pub fn record(&self) -> Option<Key> {
        (self.record_vk != 0).then_some(Key { vk: self.record_vk, mods: self.record_mods, seconds: 0 })
    }

    pub fn set_keys(&mut self, mut v: Vec<Key>) {
        if v.is_empty() {
            return;
        }
        let first = v.remove(0);
        (self.hotkey_vk, self.hotkey_mods, self.clip_seconds, self.more) = (first.vk, first.mods, first.seconds, v);
    }

    /// The clip length of key `i`.
    pub fn set_length(&mut self, i: usize, seconds: u32) {
        match i {
            0 => self.clip_seconds = seconds,
            _ => {
                if let Some(k) = self.more.get_mut(i - 1) {
                    k.seconds = seconds;
                }
            }
        }
    }

    /// The buffer must hold the longest clip.
    pub fn longest(&self) -> u32 {
        self.keys().iter().map(|k| k.seconds).max().unwrap_or(30)
    }

    /// The main key as text.
    pub fn hotkey_name(&self) -> String {
        self.keys()[0].name()
    }

    /// What the keys do, in a few words.
    pub fn keys_text(&self) -> String {
        let k = self.keys();
        if k.len() == 1 {
            return format!("{} saves the last {}", k[0].name(), crate::ui::length_name(k[0].seconds));
        }
        k.iter().take(3).map(|k| format!("{} {}", k.name(), crate::ui::length_short(k.seconds))).collect::<Vec<_>>().join(", ")
    }

    /// One more key: a free one, with the next longer length that no key has.
    pub fn next_key(&self) -> Option<Key> {
        let k = self.keys();
        if k.len() >= KEYS {
            return None;
        }
        let vk = [0x77, 0x78, 0x79, 0x76, 0x75].into_iter().find(|v| !k.iter().any(|x| x.vk == *v))?;
        let all = crate::ui::LENGTHS.iter().map(|l| l.0);
        let free: Vec<u32> = all.filter(|l| !k.iter().any(|x| x.seconds == *l)).collect();
        let seconds = free.iter().find(|l| **l > self.longest()).or(free.first()).copied()?;
        Some(Key { vk, mods: 0, seconds })
    }

    /// Give key `i` a new button. When another key has it, the two change places.
    pub fn set_key(&mut self, i: usize, vk: u32, mods: u32) {
        let mut k = self.keys();
        let Some(old) = k.get(i).copied() else { return };
        if let Some(other) = k.iter_mut().find(|x| (x.vk, x.mods) == (vk, mods)) {
            (other.vk, other.mods) = (old.vk, old.mods);
        }
        (k[i].vk, k[i].mods) = (vk, mods);
        self.set_keys(k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file of an older version has no format: then it is automatic, and a choice stays.
    #[test]
    fn format_of_an_old_file() {
        let p = std::env::temp_dir().join(format!("openclip-format-{}.ini", std::process::id()));
        for (text, want) in [("fps=30", crate::codec::AUTO), ("format=0", 0), ("format=1", 1), ("format=2", 2), ("format=77", crate::codec::AUTO)] {
            std::fs::write(&p, text).unwrap();
            assert_eq!(Settings::load_from(&p).format, want, "{text}");
        }
        std::fs::remove_file(&p).unwrap();
    }

    /// A new start of the recorder loses the replay.
    #[test]
    fn only_these_settings_restart() {
        let old = Settings::default();
        let test = |change: &dyn Fn(&mut Settings)| {
            let mut new = old.clone();
            change(&mut new);
            assert!(new != old, "the test changes nothing");
            old.restarts(&new)
        };
        let yes: [&dyn Fn(&mut Settings); 15] = [
            &|s| s.format = 2,
            &|s| s.fps = 30,
            &|s| s.height = 720,
            &|s| s.stretch = !s.stretch,
            &|s| s.bitrate = 50,
            &|s| s.encoder = "x".into(),
            &|s| s.folder = "D:\\x".into(),
            &|s| s.desktop_audio = !s.desktop_audio,
            &|s| s.mic = !s.mic,
            &|s| s.sound_device = "x".into(),
            &|s| (s.mic, s.mic_device) = (true, "x".into()),
            &|s| (s.by_hand, s.programs) = (true, vec![("C:\\x.exe".into(), "X".into())]),
            &|s| s.disk = !s.disk,
            // Else the buffer could still have pictures of other windows.
            &|s| s.only_game = !s.only_game,
            &|s| s.clip_seconds = 600,
        ];
        let no: [&dyn Fn(&mut Settings); 25] = [
            // By hand without a program is the same as automatic. And what is off can change.
            &|s| s.by_hand = true,
            &|s| s.programs = vec![("C:\\x.exe".into(), "X".into())],
            &|s| s.mic_device = "x".into(),
            &|s| s.while_game = !s.while_game,
            &|s| s.discord_mb = 10,
            &|s| s.discord = !s.discord,
            &|s| s.hotkey_vk = 0x70,
            &|s| s.hotkey_mods = 1,
            &|s| s.more.push(Key { vk: 0x71, mods: 0, seconds: 15 }),
            &|s| s.record_vk = 0x72,
            &|s| s.record_mods = 1,
            &|s| s.limit_gb = 50,
            &|s| s.screen = "x".into(),
            &|s| s.mic_volume = 50,
            &|s| s.popup = !s.popup,
            &|s| s.corner = 2,
            &|s| s.sound = !s.sound,
            &|s| s.volume = 7,
            &|s| s.name = "{date}".into(),
            &|s| s.date = 2,
            &|s| s.folders = !s.folders,
            &|s| s.updates = !s.updates,
            &|s| s.log = !s.log,
            &|s| s.told = "9.9.9".into(),
            &|s| s.games.push(("x.exe".into(), "X".into())),
        ];
        for (i, c) in yes.iter().enumerate() {
            assert!(test(c), "yes {i}");
        }
        for (i, c) in no.iter().enumerate() {
            assert!(!test(c), "no {i}");
        }
    }

    /// Editors write the file in different forms. And a file that nobody can read is not lost with the next save.
    #[test]
    fn all_forms_of_text() {
        let dir = std::env::temp_dir().join(format!("openclip-text-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let p = dir.join("openclip.ini");
        let t = "fps=30\r\nname=Caf\u{e9}\r\n";
        let wide = |b: fn(u16) -> [u8; 2]| "\u{feff}".encode_utf16().chain(t.encode_utf16()).flat_map(b).collect::<Vec<u8>>();
        for d in [t.as_bytes().to_vec(), [b"\xef\xbb\xbf", t.as_bytes()].concat(), wide(u16::to_le_bytes), wide(u16::to_be_bytes)] {
            std::fs::write(&p, d).unwrap();
            let s = Settings::load_from(&p);
            assert_eq!((s.fps, &s.name[..]), (30, "Caf\u{e9}"));
        }
        // The old code page is different on each PC. The other lines are right in all of them.
        std::fs::write(&p, b"fps=30\r\nname=Caf\xe9\r\nquality=33").unwrap();
        let s = Settings::load_from(&p);
        assert!((s.fps, s.bitrate) == (30, good_rate(0, 30, 33)) && s.name.starts_with("Caf") && !s.unread);
        write_whole(&p, "a").unwrap();
        let held = std::os::windows::fs::OpenOptionsExt::share_mode(&mut std::fs::File::options(), 0).read(true).open(&p).unwrap();
        assert!(Settings::load_from(&p).unread && Settings::load_from(&p).save().is_err());
        assert!(write_whole(&p, "bb").is_err());
        drop(held);
        assert_eq!(read_text(&p).unwrap(), "a");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_settings_keep_the_log_off() {
        let dir = std::env::temp_dir().join(format!("openclip-settings-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let p = dir.join("openclip.ini");
        assert!(Settings::load_from(&p).log);
        assert!(!Settings::load_from(&dir).log);
        for (text, on) in [(&b"fps=60"[..], true), (b"log=0", false), (b"log=1", true), (b"log=0\n\xff", false)] {
            std::fs::write(&p, text).unwrap();
            assert_eq!(Settings::load_from(&p).log, on);
        }
        std::fs::remove_file(p).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn clip_names() {
        let t = SYSTEMTIME { wYear: 2026, wMonth: 12, wDay: 21, wHour: 9, wMinute: 5, wSecond: 7, ..Default::default() };
        assert_eq!(clip_name(NAME, Some("Counter-Strike: Global Offensive"), t, 0), "Counter-Strike Global Offensive 2026-12-21 09-05-07");
        assert_eq!(clip_name("{game}", None, t, 0), "Desktop");
        assert_eq!(clip_name("?? ", None, t, 0), "OpenClip 2026-12-21 09-05-07");
        assert_eq!(clip_name("a/b  {time}.", None, t, 0), "ab 09-05-07");
        // The library finds the game in front of each form of the date.
        for (i, want) in ["2026-12-21", "21-12-2026", "12-21-2026", "20261221"].into_iter().enumerate() {
            let n = clip_name(NAME, Some("Counter-Strike 2"), t, i as u32);
            assert_eq!(n, format!("Counter-Strike 2 {want} 09-05-07"));
            assert_eq!(crate::games::bare(&n).as_deref(), Some("Counter-Strike 2"), "{n}");
        }
        assert_eq!(name_parts("{game}"), (String::new(), [true, false, false]));
        assert_eq!(name_parts("My  clip {time} x{date}"), ("My clip x".into(), [false, true, true]));
        assert_eq!(name_pattern("My: clip", [true, false, true]), "My clip {game} {time}");
        assert_eq!(name_pattern("", [false; 3]), "");
    }

    /// The files of 0.3.0 have a quality. It becomes the bitrate that the recorder made of it.
    #[test]
    fn bitrates() {
        const HD: (u32, u32) = (1920, 1080);
        let old = |w: f64, h: f64, fps: f64, q: f64| w * h * fps * 0.2 * q * q / 1e6;
        for (screen, height, size) in [(HD, 0, (1920.0, 1080.0)), (HD, 720, (1280.0, 720.0)), (HD, 1440, (1920.0, 1080.0)), ((3840, 2160), 0, (3840.0, 2160.0)), ((3440, 1440), 1080, (2580.0, 1080.0))] {
            for q in [30, 60, 70, 100] {
                let was: f64 = old(size.0, size.1, 60.0, q as f64 / 100.0);
                assert!((rate_of(screen, height, 60, q) as f64 - was.max(1.0)).abs() <= 0.5, "{screen:?} {height} {q}: {was}");
            }
        }
        assert_eq!(PRESETS.map(|p| rate_of(HD, p.2, p.3, p.4)), [2, 9, 12, 40]);
        assert_eq!((rate_of((0, 0), 0, 60, 70), rate_of((7680, 4320), 0, 240, 100)), (1, 200));

        let p = std::env::temp_dir().join(format!("openclip-rate-{}.ini", std::process::id()));
        for (text, want) in [("height=720\nquality=60\nfps=30", good_rate(720, 30, 60)), ("fps=30", good_rate(0, 30, 70)), ("quality=60\nbitrate=33", 33), ("bitrate=33\nquality=60", 33), ("bitrate=0", 1), ("bitrate=9999", 200)] {
            std::fs::write(&p, text).unwrap();
            assert_eq!(Settings::load_from(&p).bitrate, want, "{text}");
        }
        std::fs::write(&p, "encoder=Intel\u{ae} Quick Sync Video H.264 Encoder MFT").unwrap();
        assert_eq!(Settings::load_from(&p).encoder, "Intel\u{ae} Quick Sync Video H.264 Encoder MFT");
        std::fs::remove_file(p).unwrap();
        assert!(RATES.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn slider_lengths() {
        let s = stops();
        assert!(s.windows(2).all(|w| w[0] < w[1]) && (s[0], s[s.len() - 1]) == (5, 600), "{s:?}");
        assert!([15, 30, 60, 120, 300, 600].iter().all(|v| s.contains(v)));
        for (i, v) in s.iter().enumerate() {
            assert!((stop_place(&s, *v) - i as f32 / (s.len() - 1) as f32).abs() < 0.001);
        }
        assert!(stop_place(&s, 95) > stop_place(&s, 90) && stop_place(&s, 95) < stop_place(&s, 105));
    }

    #[test]
    fn typed_lengths() {
        for (t, want) in [("45", 45), (" 45 s", 45), ("45sec", 45), ("1:30", 90), ("2 min", 120), ("1.5 min", 90), ("1,5m", 90), ("10:00", 600), ("5", 5), ("3", 5), ("601", 600), ("11 min", 600)] {
            assert_eq!(parse_length(t), Some(want), "{t}");
        }
        for t in ["", "1:75", "2 h", "abc", "-5", ":", "nan", "inf"] {
            assert_eq!(parse_length(t), None, "{t}");
        }
    }

    #[test]
    fn several_keys() {
        let mut s = Settings { clip_seconds: 30, ..Default::default() };
        let k = s.next_key().unwrap();
        assert_eq!(k, Key { vk: 0x78, mods: 0, seconds: 60 });
        s.set_keys([s.keys(), vec![k]].concat());
        assert_eq!((s.clip_seconds, s.longest(), s.keys().len()), (30, 60, 2));
        // The same button on two keys is not possible: they change places.
        s.set_key(1, 0x77, 0);
        assert_eq!(s.keys().iter().map(|k| k.vk).collect::<Vec<_>>(), [0x78, 0x77]);
        s.set_key(0, 0x41, 2);
        assert_eq!(s.hotkey_name(), "Ctrl+A");
        while let Some(k) = s.next_key() {
            s.more.push(k);
        }
        assert_eq!(s.keys().len(), KEYS);
        // The first key goes away: the second takes its place.
        let rest = s.keys()[1..].to_vec();
        s.set_keys(rest.clone());
        assert_eq!(s.keys(), rest);
        s.set_keys(vec![]);
        assert_eq!(s.keys(), rest);
    }
}
