//! Games: which game runs now, and which game a clip shows.
//!
//! The recorder writes the game next to the data of the clip, in the NTFS stream `openclip.game`.
//! It stays with the file when the file gets a new name or a new folder.
//! Clips of other programs have no such stream. There the folder or the file name gives the game.

use crate::app::wide;
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, TRUE};
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindow, IsWindowVisible};

/// The label of clips without a game.
pub const DESKTOP: &str = "Desktop";

// ---------------------------------------------------------------- the game that runs

/// What we know about a program.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum Verdict {
    Game(String),
    /// Certain: not a game. No second look.
    Never,
    /// No sign of a game yet. Some signs come some seconds after the start.
    #[default]
    Unknown,
}

/// Look again at an unknown program this long after it came to the front.
const AGAIN: [u64; 4] = [2, 5, 15, 60];

/// Looks at the window in front, from time to time. A save asks for the game of the last seconds.
#[derive(Default)]
pub struct Watch {
    seen: VecDeque<Option<String>>,
    last: (isize, u32),
    /// The window fills its screen. Some games do that only some seconds after their start.
    covers: bool,
    title: String,
    verdict: Verdict,
    /// When this window came to the front, and how many of `AGAIN` are done.
    since: Option<Instant>,
    tries: usize,
    /// So many of the last looks saw this window.
    looks: usize,
    exe: String,
    /// The games that the user added: program and name.
    own: Vec<(String, String)>,
    /// The last game, until its window is gone.
    pub playing: Option<Game>,
}

#[derive(Clone)]
pub struct Game {
    pub name: String,
    pub exe: String,
    pub window: isize,
    /// Seconds since 1970.
    pub since: u64,
}

impl Watch {
    /// The user changed the list of own games: what we know now may be wrong.
    pub fn set_own(&mut self, own: &[(String, String)]) {
        if self.own != own {
            self.own = own.to_vec();
            (self.last, self.playing) = ((0, 0), None);
        }
    }

    /// Look one time. `keep` is the number of looks that belong to one clip.
    pub unsafe fn look(&mut self, keep: usize) {
        self.see();
        self.count(keep);
    }

    fn count(&mut self, keep: usize) {
        let game = if let Verdict::Game(g) = &self.verdict { Some(g.clone()) } else { None };
        self.looks += 1;
        self.seen.push_back(game.clone());
        while self.seen.len() > keep.max(1) {
            self.seen.pop_front();
        }
        // The signs came late: the looks before belong to the game too.
        if game.is_some() {
            self.seen.iter_mut().rev().take(self.looks).for_each(|s| *s = game.clone());
        }
    }

    /// Which window is in front, and is it a game?
    pub unsafe fn see(&mut self) {
        let h = GetForegroundWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let covers = crate::screens::covers(h);
        let new = (h.0 as isize, pid) != self.last;
        if new {
            // Another window of the same game, for example after its start.
            let same = pid == self.last.1 && matches!(self.verdict, Verdict::Game(_));
            self.last = (h.0 as isize, pid);
            if !same {
                self.exe = exe_of(pid).unwrap_or_default();
                (self.since, self.tries, self.looks) = (Some(Instant::now()), 0, 0);
                // Back to the game: it stays a game, also in a small window.
                // All programs in Java have the same file.
                self.verdict = self.playing.as_ref().filter(|p| p.exe == self.exe && !is_java(&self.exe)).map_or(Verdict::Unknown, |p| Verdict::Game(p.name.clone()));
            }
        }
        if self.verdict == Verdict::Unknown {
            let late = self.tries < AGAIN.len() && self.since.map_or(false, |t| t.elapsed() >= Duration::from_secs(AGAIN[self.tries]));
            self.tries += late as usize;
            // Only Java needs the title at each look. Other programs change it all the time.
            let java = is_java(&self.exe);
            if new || late || covers != self.covers || java {
                let title = title_of(h);
                if !java || new || late || title != self.title {
                    self.verdict = judge(&self.exe, &title, covers, &self.own, &known_path());
                }
                self.title = title;
            }
        }
        self.covers = covers;
        if self.playing.as_ref().map_or(false, |g| !IsWindow(HWND(g.window as *mut _)).as_bool()) {
            self.playing = None;
        }
        if let Verdict::Game(name) = &self.verdict {
            // Some games make a new window after their start. It is the same game.
            let same = self.playing.as_ref().filter(|p| p.name == *name);
            if same.map_or(true, |p| p.window != self.last.0) {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |t| t.as_secs());
                let since = same.map_or(now, |p| p.since);
                self.playing = Some(Game { name: name.clone(), exe: self.exe.clone(), window: self.last.0, since });
            }
        }
    }

    /// The window in front at the last look.
    pub fn front(&self) -> isize {
        self.last.0
    }

    /// The game that was in front for the longest time. A short look at the desktop does not count.
    /// `looks` is the length of the clip.
    pub fn game(&self, looks: usize) -> Option<String> {
        let seen: Vec<_> = self.seen.iter().rev().take(looks.max(1)).collect();
        let count = |g: &str| seen.iter().filter(|x| x.as_deref() == Some(g)).count();
        let best = seen.iter().filter_map(|x| x.as_ref()).max_by_key(|g| count(g))?;
        (count(best) * 4 >= seen.len()).then(|| best.clone())
    }
}

unsafe fn title_of(h: HWND) -> String {
    let mut b = [0u16; 200];
    let n = GetWindowTextW(h, &mut b);
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}

/// Does this process run, and is it OpenClip?
pub fn runs(pid: u32) -> bool {
    unsafe { exe_of(pid) }.map_or(false, |e| e.to_lowercase().contains("openclip"))
}

pub unsafe fn exe_of(pid: u32) -> Option<String> {
    let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut b = [0u16; 1024];
    let mut n = b.len() as u32;
    let ok = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n).is_ok();
    let _ = CloseHandle(p);
    ok.then(|| String::from_utf16_lossy(&b[..n as usize]))
}

fn is_java(exe: &str) -> bool {
    file_of(exe).starts_with("java")
}

/// The file name in small letters.
fn file_of(exe: &str) -> String {
    exe.rsplit('\\').next().unwrap_or("").to_lowercase()
}

/// Programs that are never a game, but can look like one: they fill the screen, or they lie in the folder of a store.
const NEVER: &[&str] = &[
    // Browsers
    "chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "zen", "librewolf", "waterfox", "arc", "chromium", "thorium", "msedgewebview2",
    // Films and music
    "vlc", "mpv", "mpvnet", "mpc-hc", "mpc-hc64", "mpc-be", "mpc-be64", "potplayer", "potplayermini", "potplayermini64", "wmplayer", "microsoft.media.player", "plex", "kodi", "stremio", "spotify", "netflix",
    // Recorders and chat
    "obs64", "obs32", "streamlabs obs", "medal", "medalencoder", "discord", "discordptb", "discordcanary", "teamspeak", "ts3client_win64", "ts3client_win32", "slack", "teams", "ms-teams", "zoom", "whatsapp", "telegram", "anydesk", "teamviewer", "parsecd", "nvidia app", "nvidia overlay", "nvidia share",
    // Stores and launchers
    "steam", "steamwebhelper", "epicgameslauncher", "epicwebhelper", "riot client", "riotclientux", "riotclientservices", "leagueclient", "leagueclientux", "galaxyclient", "upc", "ubisoftconnect", "uplaywebcore", "eadesktop", "ealauncher", "origin", "battle.net", "playnite.desktopapp", "playnite.fullscreenapp", "launcher", "rockstar-games-launcher", "socialclubhelper", "minecraftlauncher", "modrinth app", "curseforge", "prismlauncher", "itch",
    // Tools that make games or pictures
    "unity", "unity hub", "unrealeditor", "ue4editor", "godot", "blender", "krita", "aseprite", "photoshop", "code", "devenv", "resolve", "capcut", "explorer", "wallpaper32", "wallpaper64",
];

/// Parts of a game that are not the game, and OpenClip itself: its file can have the name "openclip (2).exe".
fn is_helper(stem: &str) -> bool {
    ["openclip", "unitycrashhandler", "crashreport", "crashhandler", "easyanticheat", "beservice", "vc_redist", "vcredist", "unins"].iter().any(|w| stem.starts_with(w))
}

/// Is this program a game? The first sure sign decides. A guess is never enough: then the clip stays "Desktop".
/// `own` = the games that the user added, `list` = the file with the known games.
pub unsafe fn judge(exe: &str, title: &str, covers: bool, own: &[(String, String)], list: &Path) -> Verdict {
    use Verdict::*;
    if exe.is_empty() {
        return Unknown;
    }
    if let Some(g) = own.iter().find(|g| same_program(&g.0, exe)) {
        return Game(g.1.clone());
    }
    if is_never(exe) {
        return Never;
    }
    // Minecraft runs in Java. The window title is the only sign.
    if is_java(exe) {
        return if title.starts_with("Minecraft") { Game("Minecraft".into()) } else { Unknown };
    }
    // For a place in the path only these letters change: the small form of others can be longer, for example of "İ".
    let (low, plain) = (exe.to_lowercase(), exe.to_ascii_lowercase());
    if let Some(i) = plain.find("\\steamapps\\common\\") {
        let Some((dir, _)) = exe[i + 18..].split_once('\\') else { return Unknown };
        let app = steam_app(&exe[..i + 10], dir);
        let kind = app.as_ref().and_then(|a| steam_kind(&steam_folder()?.join("appcache"), a.0));
        // Steam knows its tools. Without an answer it is a game, as nearly all of its programs are.
        let game = kind.map_or(!["steamvr", "steamworks shared"].contains(&dir.to_lowercase().as_str()), |k| ["game", "demo", "beta", "mod"].contains(&k.as_str()));
        return if game { Game(clean(&app.map_or(dir.to_string(), |a| a.1))) } else { Never };
    }
    if let Some(n) = epic_name(&low) {
        return Game(clean(&n));
    }
    if let Some(n) = known(list, &low, covers) {
        return Game(clean(&n));
    }
    for store in ["\\riot games\\", "\\xboxgames\\", "\\gog games\\", "\\ubisoft game launcher\\games\\", "\\ea games\\", "\\origin games\\"] {
        if let Some(i) = plain.find(store) {
            // A program without its own folder is a part of the store.
            return exe[i + store.len()..].split_once('\\').map_or(Never, |(dir, _)| if dir == "Riot Client" { Never } else { Game(clean(dir)) });
        }
    }
    if known_to_windows(exe) || (covers && has_engine(exe)) {
        return Game(name_of(exe, list));
    }
    Unknown
}

/// A part of Windows, a launcher, a browser and so on.
pub fn is_never(exe: &str) -> bool {
    let (low, file) = (exe.to_lowercase(), file_of(exe));
    let stem = file.strip_suffix(".exe").unwrap_or(&file);
    let windows = std::env::var("SystemRoot").unwrap_or("C:\\Windows".into()).to_lowercase() + "\\";
    low.starts_with(&windows) || NEVER.contains(&stem) || is_helper(stem)
}

/// The best name for a program that is a game.
pub unsafe fn name_of(exe: &str, list: &Path) -> String {
    let stem = || Path::new(exe).file_stem().map_or(String::new(), |s| s.to_string_lossy().into_owned());
    known(list, &exe.to_lowercase(), true).map(|n| clean(&n)).or_else(|| version_name(exe)).or_else(|| folder_name(exe)).unwrap_or_else(stem)
}

/// The same file. Some programs get a new folder with each update: one folder with a number may be different.
pub fn same_program(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase() {
        return true;
    }
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (a, b): (Vec<_>, Vec<_>) = (a.split('\\').collect(), b.split('\\').collect());
    let number = |t: &str| t.bytes().filter(|c| c.is_ascii_digit()).count() >= 2;
    let mut other = a.iter().zip(&b).filter(|x| x.0 != x.1);
    a.len() == b.len() && a.last() == b.last() && other.next().map_or(true, |x| number(x.0) && number(x.1)) && other.next().is_none()
}

/// The files that the engines of games put next to a finished game.
fn has_engine(exe: &str) -> bool {
    let p = Path::new(exe);
    let (Some(dir), Some(stem)) = (p.parent(), p.file_stem()) else { return false };
    let stem = stem.to_string_lossy();
    let unity = || dir.join("UnityPlayer.dll").exists() && dir.join(format!("{stem}_Data")).is_dir();
    let unreal = || stem.to_lowercase().ends_with("-shipping") && exe.to_lowercase().contains("\\binaries\\win");
    unity() || unreal() || dir.join("data.win").exists() || dir.join(format!("{stem}.pck")).exists()
}

/// All windows that people see: the process and the title.
unsafe fn windows() -> Vec<(u32, String)> {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        if IsWindowVisible(h).as_bool() && GetWindowTextLengthW(h) > 0 {
            let mut pid = 0;
            GetWindowThreadProcessId(h, Some(&mut pid));
            (*(l.0 as *mut Vec<(u32, String)>)).push((pid, title_of(h)));
        }
        TRUE
    }
    let mut all: Vec<(u32, String)> = vec![];
    let _ = EnumWindows(Some(each), LPARAM(&mut all as *mut _ as isize));
    all
}

/// The open programs that the user can add: file and name. Games that we know are not in it.
pub unsafe fn programs(own: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    for (pid, title) in windows() {
        let Some(exe) = exe_of(pid) else { continue };
        if is_never(&exe) || out.iter().any(|o| o.0 == exe) || matches!(judge(&exe, &title, false, own, &known_path()), Verdict::Game(_)) {
            continue;
        }
        let name = name_of(&exe, &known_path());
        out.push((exe, name));
    }
    out
}

/// The open programs that can have their own sound: file and name. Also games, browsers and players,
/// and a voice chat program that has no window now. Not the ones in `own`.
pub unsafe fn with_sound(own: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    let folder = std::env::var("SystemRoot").unwrap_or("C:\\Windows".into()).to_lowercase() + "\\";
    for pid in windows().into_iter().map(|w| w.0).chain(crate::audio::chat()) {
        let Some(exe) = exe_of(pid) else { continue };
        let file = file_of(&exe);
        if exe.to_lowercase().starts_with(&folder) || is_helper(&file) || out.iter().chain(own).any(|o| file_of(&o.0) == file) {
            continue;
        }
        let name = name_of(&exe, &known_path());
        out.push((exe, name));
    }
    out
}

// ---------------------------------------------------------------- the list of known games

/// A file with the program and the name of many games, from the public list of Discord. See `discord::save_known`.
pub fn known_path() -> PathBuf {
    crate::settings::Settings::path().with_file_name("openclip-games.txt")
}

/// The name of the game that has this program. Only the end of the path is in the list.
/// A file name alone can also belong to another program. It counts only when the window covers its screen.
fn known(list: &Path, exe: &str, covers: bool) -> Option<String> {
    let text = std::fs::read_to_string(list).ok()?;
    let found = text.lines().filter_map(|l| l.split_once('|')).filter(|(end, _)| {
        exe.strip_suffix(end).map_or(false, |r| r.ends_with('\\')) && (covers || end.contains('\\'))
    });
    found.max_by_key(|x| x.0.len()).map(|x| x.1.to_string())
}

fn clean(n: &str) -> String {
    n.chars().filter(|c| !"™®©".contains(*c)).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Steam has a small text file for each game, with the number, the name and the folder.
fn steam_app(apps: &str, dir: &str) -> Option<(u32, String)> {
    let value = |t: &str, key: &str| t.lines().find_map(|l| l.trim().strip_prefix(&format!("\"{key}\""))).map(|v| v.trim().trim_matches('"').to_string());
    std::fs::read_dir(apps).ok()?.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("appmanifest_")).find_map(|e| {
        let t = std::fs::read_to_string(e.path()).ok()?;
        value(&t, "installdir").filter(|d| d.eq_ignore_ascii_case(dir))?;
        Some((value(&t, "appid")?.parse().ok()?, value(&t, "name")?))
    })
}

/// The folder of the Steam program. The games can be on another drive.
unsafe fn steam_folder() -> Option<PathBuf> {
    let mut v = [0u16; 512];
    let mut len = 1024u32;
    RegGetValueW(HKEY_CURRENT_USER, w!("Software\\Valve\\Steam"), w!("SteamPath"), RRF_RT_REG_SZ, None, Some(v.as_mut_ptr() as *mut _), Some(&mut len)).is_ok().then(|| PathBuf::from(String::from_utf16_lossy(&v[..(len as usize / 2).saturating_sub(1)])))
}

/// What Steam says about an app: "game", "application", "tool" and so on.
/// Newer versions of Steam have 256 small files, older ones a single large one. Any other form gives None.
fn steam_kind(cache: &Path, id: u32) -> Option<String> {
    if let Ok(files) = std::fs::read_dir(cache.join("appinfo")) {
        let kind = files.flatten().find_map(|f| kind_in_part(&std::fs::read(f.path()).ok()?, id));
        if kind.is_some() {
            return kind;
        }
    }
    let mut f = std::fs::File::open(cache.join("appinfo.vdf")).ok()?;
    let mut head = [0u8; 16];
    f.read_exact(&mut head).ok()?;
    if number(&head, 0)? != 0x0756_4429 {
        return None;
    }
    // The names of all fields are at the end. Each app has its number and its size, so we can jump over it.
    let names = u64::from_le_bytes(head[8..].try_into().ok()?);
    let mut at = 16u64;
    while at < names {
        f.seek(SeekFrom::Start(at)).ok()?;
        let mut h = [0u8; 8];
        f.read_exact(&mut h).ok()?;
        let size = number(&h, 4)? as u64;
        if number(&h, 0)? == id && size < 16 << 20 {
            let mut app = vec![0u8; size as usize];
            f.read_exact(&mut app).ok()?;
            f.seek(SeekFrom::Start(names + 4)).ok()?;
            let mut t = vec![];
            f.read_to_end(&mut t).ok()?;
            return kind_of(app.get(60..)?, &t.split(|c| *c == 0).collect::<Vec<_>>());
        }
        at += 8 + size;
    }
    None
}

fn number(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn find(b: &[u8], what: &[u8]) -> Option<usize> {
    b.windows(what.len()).position(|w| w == what)
}

/// One of the 256 files: the names of the fields, then the apps.
fn kind_in_part(b: &[u8], id: u32) -> Option<String> {
    let mut app = [0, 0, 0, 0, 0, 2, 1, 0, 0, 0, 0, 0, 0, 0];
    app[10..].copy_from_slice(&id.to_le_bytes());
    // The first two names are always these, so an app starts with fields 0 and 1.
    let at = find(b, &app)?;
    let from = find(&b[..at], b"appinfo\0appid\0")?;
    kind_of(&b[at..], &b[from..at].split(|c| *c == 0).collect::<Vec<_>>())
}

/// Go through the fields to `appinfo`, `common`, `type`.
fn kind_of(b: &[u8], names: &[&[u8]]) -> Option<String> {
    let (mut at, mut path) = (0, vec![]);
    loop {
        let form = *b.get(at)?;
        at += 1;
        if form == 8 {
            path.pop()?;
            continue;
        }
        let name = *names.get(number(b, at)? as usize)?;
        at += 4;
        match form {
            0 => path.push(name),
            1 => {
                let end = at + b.get(at..)?.iter().position(|c| *c == 0)?;
                if name == b"type" && path == [&b"appinfo"[..], b"common"] {
                    return Some(String::from_utf8_lossy(&b[at..end]).to_lowercase());
                }
                at = end + 1;
            }
            2 | 3 | 4 | 6 => at += 4,
            7 | 10 => at += 8,
            _ => return None,
        }
    }
}

/// Epic has one JSON file for each game.
fn epic_name(exe: &str) -> Option<String> {
    let dir = PathBuf::from(std::env::var("ProgramData").ok()?).join("Epic\\EpicGamesLauncher\\Data\\Manifests");
    let value = |t: &str, key: &str| {
        let i = t.find(&format!("\"{key}\""))? + key.len() + 2;
        let r = t[i..].trim_start_matches([':', ' ']).strip_prefix('"')?;
        Some(r[..r.find("\",").or_else(|| r.find("\"\n")).unwrap_or(0)].replace("\\\\", "\\"))
    };
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let t = std::fs::read_to_string(e.path()).ok()?;
        let place = value(&t, "InstallLocation")?.to_lowercase().replace('/', "\\");
        (!place.is_empty() && exe.starts_with(&format!("{}\\", place.trim_end_matches('\\')))).then(|| value(&t, "DisplayName"))?
    })
}

/// Windows has its own list of games, for the Game Bar.
unsafe fn known_to_windows(exe: &str) -> bool {
    let mut root = HKEY::default();
    if RegOpenKeyExW(HKEY_CURRENT_USER, w!("System\\GameConfigStore\\Children"), 0, KEY_READ, &mut root).is_err() {
        return false;
    }
    let mut hit = false;
    for i in 0.. {
        let mut name = [0u16; 256];
        let mut n = name.len() as u32;
        if RegEnumKeyExW(root, i, PWSTR(name.as_mut_ptr()), &mut n, None, PWSTR::null(), None, None).is_err() {
            break;
        }
        let mut v = [0u16; 1024];
        let mut len = 2048u32;
        if RegGetValueW(root, PCWSTR(name.as_ptr()), w!("MatchedExeFullPath"), RRF_RT_REG_SZ, None, Some(v.as_mut_ptr() as *mut _), Some(&mut len)).is_ok() {
            let p = String::from_utf16_lossy(&v[..(len as usize / 2).saturating_sub(1)]);
            if !p.is_empty() && same_program(&p, exe) {
                hit = true;
                break;
            }
        }
    }
    let _ = RegCloseKey(root);
    hit
}

/// Unreal games are in `<game>\<project>\Binaries\Win64`.
fn folder_name(exe: &str) -> Option<String> {
    let i = exe.to_ascii_lowercase().find("\\binaries\\win")?;
    let mut parts = exe[..i].rsplit('\\');
    let project = parts.next()?;
    Some(parts.next().filter(|p| !p.ends_with(':') && !p.eq_ignore_ascii_case("games")).unwrap_or(project).to_string())
}

/// The product name in the program file.
unsafe fn version_name(exe: &str) -> Option<String> {
    let f = wide(exe);
    let n = GetFileVersionInfoSizeW(PCWSTR(f.as_ptr()), None);
    let mut b = vec![0u8; n as usize];
    if n == 0 || GetFileVersionInfoW(PCWSTR(f.as_ptr()), 0, n, b.as_mut_ptr() as *mut _).is_err() {
        return None;
    }
    let get = |q: &str| -> Option<(*const u16, u32)> {
        let q = wide(q);
        let (mut p, mut l) = (std::ptr::null_mut(), 0);
        (VerQueryValueW(b.as_ptr() as *const _, PCWSTR(q.as_ptr()), &mut p, &mut l).as_bool() && l > 0).then_some((p as *const u16, l))
    };
    let (lang, _) = get("\\VarFileInfo\\Translation")?;
    let lang = format!("{:04x}{:04x}", *lang, *lang.add(1));
    ["ProductName", "FileDescription"].iter().find_map(|k| {
        let (p, l) = get(&format!("\\StringFileInfo\\{lang}\\{k}"))?;
        let t = clean(String::from_utf16_lossy(std::slice::from_raw_parts(p, l as usize)).trim_end_matches('\0'));
        let t = t.trim_end_matches('.').to_string();
        // Some games keep the name of their engine there.
        (!t.is_empty() && !["unrealengine", "unity", "unityplayer", "bootstrappackagedgame"].contains(&key(&t).as_str())).then_some(t)
    })
}

// ---------------------------------------------------------------- the game of a clip

fn stream(clip: &Path) -> PathBuf {
    PathBuf::from(format!("{}:openclip.game", clip.display()))
}

/// The label of a clip as it is on the disk, for a copy of the clip.
pub fn label(clip: &Path) -> Option<String> {
    std::fs::read_to_string(stream(clip)).ok()
}

/// Write the game to the clip. The time of the file stays, so the order of the library stays.
pub fn set(clip: &Path, game: &str) -> std::io::Result<()> {
    let time = std::fs::metadata(clip)?.modified()?;
    std::fs::write(stream(clip), game)?;
    std::fs::OpenOptions::new().write(true).open(clip)?.set_modified(time)
}

/// The game of a clip: our own label, then the folder, then the start of the file name.
pub fn of(clip: &Path, root: &Path) -> Option<String> {
    if let Ok(t) = std::fs::read_to_string(stream(clip)) {
        return (!t.trim().is_empty()).then(|| t.trim().to_string());
    }
    // Medal, ShadowPlay and others make one folder for each game.
    let dir = clip.parent()?;
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if dir != root && !plain_word(&name) {
        return Some(name);
    }
    let stem = clip.file_stem()?.to_string_lossy().into_owned();
    // "Rocket League 2026-01-02 03-04-05": the text before the time.
    bare(&stem).filter(|b| !b.is_empty())
}

/// Two spellings of one game have the same key: "Counter-Strike: Global Offensive" and "Counter-StrikeGlobal Offensive".
pub fn key(game: &str) -> String {
    let k: String = game.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
    k.strip_prefix("tomclancys").map(String::from).unwrap_or(k)
}

/// Words that programs use for files and folders. They are not games.
fn plain_word(n: &str) -> bool {
    const W: [&str; 22] = [
        "", "openclip", "clip2", "clip", "clips", "replay", "replays", "video", "videos", "capture", "captures", "recording", "recordings", "highlights", "exports", "edited", "medal", "medaltv", "obs",
        "screenrecording", "favorites", "bandicam",
    ];
    W.contains(&key(n).as_str())
}

/// The name without the date and time at its end. None when it has no date.
/// The text is empty when only a plain word like "Clip" is left.
pub fn bare(stem: &str) -> Option<String> {
    let end = stem.trim_end_matches(".DVR");
    let head = end.trim_end_matches(|c: char| c.is_ascii_digit() || "-_.: TZ".contains(c));
    let digits = end[head.len()..].bytes().filter(|b| b.is_ascii_digit()).count();
    if digits < 8 {
        return None;
    }
    let mut head = head.trim_end_matches(['-', '_', ' ']).to_string();
    // A digit of the name itself, as in "Counter-Strike 2 2026-12-21", belongs to the name.
    let tail = end[head.len()..].trim_start_matches(['-', '_', ' ']);
    if let Some((first, rest)) = tail.split_once([' ', '_']) {
        if first.len() <= 2 && first.bytes().all(|b| b.is_ascii_digit()) && rest.bytes().filter(|b| b.is_ascii_digit()).count() >= 8 && !head.is_empty() {
            head = format!("{head} {first}");
        }
    }
    Some(if plain_word(&head) { String::new() } else { head })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The small form of "İ" is one byte longer. That moved all places after it.
    #[test]
    fn a_letter_that_grows() {
        let none = Path::new("C:\\no such list.txt");
        for (path, want) in [("D:\\OYUN KÜTÜPHANESİ\\steamapps\\common\\Rust\\rust.exe", "Rust"), ("D:\\İİ\\steamapps\\common\\原神\\game.exe", "原神"), ("D:\\İ\\Riot Games\\VALORANT\\v.exe", "VALORANT")] {
            assert_eq!(unsafe { judge(path, "", true, &[], none) }, Verdict::Game(want.into()));
        }
        assert_eq!(folder_name("D:\\İİ\\Fun\\Pro\\Binaries\\Win64\\x.exe").as_deref(), Some("Fun"));
    }

    #[test]
    fn names() {
        for (stem, want) in [
            ("OpenClip 2026-12-21 21-48-10", Some("")),
            ("Clip_26-09-19_23.45_2", Some("")),
            ("Clip_13.04.26_22.13", Some("")),
            ("2026-04-28 17-52-47", Some("")),
            ("Roblox-2026-02-20T23_54_32.322Z", Some("Roblox")),
            ("Counter-Strike 2 2026-12-21 21-48-10", Some("Counter-Strike 2")),
            ("Rocket League 2024.01.02 - 03.04.05.06.DVR", Some("Rocket League")),
            ("Ace on Mirage", None),
            ("Round 12", None),
        ] {
            assert_eq!(bare(stem).as_deref(), want, "{stem}");
        }
        assert_eq!(key("Counter-Strike: Global Offensive"), key("Counter-StrikeGlobal Offensive"));
        assert_eq!(key("Tom Clancy's Rainbow Six Siege"), key("Rainbow Six Siege"));
        let root = Path::new("C:\\none");
        assert_eq!(of(Path::new("C:\\none\\Rocket League\\Clip_26-05-19_21.39.mp4"), root).as_deref(), Some("Rocket League"));
        assert_eq!(of(Path::new("C:\\none\\Clips\\a.mp4"), root), None);
    }

    #[test]
    fn longest_game_wins() {
        let mut w = Watch::default();
        w.seen.extend([None, Some("A".into()), Some("A".into()), Some("B".into()), None]);
        assert_eq!(w.game(99).as_deref(), Some("A"));
        w.seen = (0..15).map(|i| (i < 2).then(|| "A".to_string())).collect();
        assert_eq!(w.game(99), None);
    }

    /// A sign that comes late counts for the whole time of the window, but not for the window before.
    #[test]
    fn late_signs_count() {
        let mut w = Watch::default();
        for _ in 0..3 {
            w.count(9);
        }
        w.looks = 0;
        w.count(9);
        w.verdict = Verdict::Game("A".into());
        w.count(9);
        assert_eq!(w.seen, [None, None, None, Some("A".to_string()), Some("A".into())]);
    }

    #[test]
    fn what_is_a_game() {
        let dir = std::env::temp_dir().join("openclip judge");
        let _ = std::fs::remove_dir_all(&dir);
        let make = |f: &str| {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
            p.display().to_string()
        };
        let list = dir.join("list.txt");
        make("list.txt");
        std::fs::write(&list, "win64\\cs2.exe|Counter-Strike 2\r\nexodus.exe|EXODUS\r\nfolder\\exodus.exe|Exodus Two\r\n").unwrap();
        make("unity\\UnityPlayer.dll");
        make("unity\\Fun_Data\\x");
        let (unity, tool) = (make("unity\\Fun.exe"), make("unity\\Other.exe"));
        let unreal = make("Nice Game\\Nice\\Binaries\\Win64\\Nice-Win64-Shipping.exe");
        let own = [("C:\\Own\\App_1.20\\chrome.exe".to_string(), "Mine".to_string())];
        let game = |n: &str| Verdict::Game(n.into());
        use Verdict::*;
        for (exe, title, covers, want) in [
            // The user always wins, also after an update of the program.
            ("C:\\Own\\App_1.20\\chrome.exe", "", false, game("Mine")),
            ("c:\\own\\app_1.31\\Chrome.exe", "", false, game("Mine")),
            ("C:\\Own\\chrome.exe", "", true, Never),
            // The end of the path is enough. A file name alone needs a covered screen.
            ("E:\\Any\\bin\\Win64\\CS2.exe", "", false, game("Counter-Strike 2")),
            ("E:\\notwin64\\cs2.exe", "", true, Unknown),
            ("E:\\Wallet\\Exodus.exe", "", false, Unknown),
            ("E:\\Wallet\\Exodus.exe", "", true, game("EXODUS")),
            ("E:\\folder\\Exodus.exe", "", true, game("Exodus Two")),
            ("E:\\jre\\bin\\javaw.exe", "Minecraft 1.21", false, game("Minecraft")),
            ("E:\\jre\\bin\\javaw.exe", "IntelliJ", true, Unknown),
            (&unity, "", true, game("Fun")),
            (&unity, "", false, Unknown),
            (&tool, "", true, Unknown),
            (&unreal, "", true, game("Nice Game")),
            ("E:\\Riot Games\\VALORANT\\live\\x.exe", "", false, game("VALORANT")),
            ("E:\\Riot Games\\Riot Client\\x.exe", "", true, Never),
            ("E:\\XboxGames\\Halo\\Content\\halo.exe", "", false, game("Halo")),
            ("E:\\None\\steamapps\\common\\Some Game\\UnityCrashHandler64.exe", "", false, Never),
            ("E:\\None\\steamapps\\common\\Some Game\\some.exe", "", false, game("Some Game")),
            // Full screen alone is not a sign.
            ("E:\\Tools\\player.exe", "Film", true, Unknown),
            ("C:\\Windows\\System32\\notepad.exe", "", true, Never),
            ("E:\\OBS\\obs64.exe", "", true, Never),
            ("", "", true, Unknown),
        ] {
            assert_eq!(unsafe { judge(exe, title, covers, &own, &list) }, want, "{exe} {title} {covers}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn same_programs() {
        let r = |v: &str, f: &str| format!("C:\\Roblox\\Versions\\version-{v}\\{f}.exe");
        assert!(same_program(&r("c1f9d0", "player"), &r("77ab01", "PLAYER")));
        assert!(!same_program(&r("c1f9d0", "player"), &r("77ab01", "studio")));
        assert!(!same_program("C:\\a\\game.exe", "C:\\b\\game.exe"));
        assert!(!same_program("C:\\a\\game.exe", "D:\\x\\a\\game.exe"));
    }

    /// Both forms of the file with the types, made by hand.
    #[test]
    fn steam_types() {
        let app = |id: u32, kind: &str| {
            let mut b = vec![0, 0, 0, 0, 0, 2, 1, 0, 0, 0];
            b.extend(id.to_le_bytes());
            b.extend([0, 2, 0, 0, 0, 1, 3, 0, 0, 0, b'x', 0, 7, 3, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 1, 4, 0, 0, 0]);
            b.extend(kind.bytes());
            b.extend([0, 8, 8, 8]);
            b
        };
        let names = b"appinfo\0appid\0common\0name\0type\0";
        let part = [&[1u8; 40][..], names, &[9; 20], &app(730, "Game"), &[9; 20], &app(431960, "Application")].concat();
        assert_eq!(kind_in_part(&part, 730).as_deref(), Some("game"));
        assert_eq!(kind_in_part(&part, 431960).as_deref(), Some("application"));
        assert_eq!(kind_in_part(&part, 5), None);
        // A file that ends too early must not crash.
        for n in 0..part.len() {
            let _ = kind_in_part(&part[..n], 431960);
        }
        let dir = std::env::temp_dir().join("openclip steam types");
        std::fs::create_dir_all(&dir).unwrap();
        let mut old = vec![];
        for (id, kind) in [(730u32, "Game"), (431960, "Application")] {
            let a = [&[7u8; 60][..], &app(id, kind)].concat();
            old.extend(id.to_le_bytes());
            old.extend((a.len() as u32).to_le_bytes());
            old.extend(a);
        }
        let head = [&0x0756_4429u32.to_le_bytes()[..], &1u32.to_le_bytes(), &(16 + old.len() as u64).to_le_bytes()].concat();
        std::fs::write(dir.join("appinfo.vdf"), [&head[..], &old, &5u32.to_le_bytes(), names].concat()).unwrap();
        assert_eq!(steam_kind(&dir, 431960).as_deref(), Some("application"));
        assert_eq!(steam_kind(&dir, 5), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn label_stays_with_the_file() {
        let a = std::env::temp_dir().join("openclip label a.mp4");
        let b = a.with_file_name("openclip label b.mp4");
        std::fs::write(&a, "x").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(5000);
        std::fs::OpenOptions::new().write(true).open(&a).unwrap().set_modified(old).unwrap();
        set(&a, "PEAK").unwrap();
        assert!(std::fs::metadata(&a).unwrap().modified().unwrap().duration_since(old).unwrap().as_secs() < 1);
        std::fs::rename(&a, &b).unwrap();
        assert_eq!(of(&b, &std::env::temp_dir()).as_deref(), Some("PEAK"));
        std::fs::remove_file(&b).unwrap();
    }

    /// The names of real programs: OPENCLIP_TEST_FILES, with `;` between them.
    #[test]
    #[ignore]
    fn detect() {
        for f in std::env::var("OPENCLIP_TEST_FILES").unwrap().split(';') {
            let t = Instant::now();
            let v = unsafe { judge(f, "", false, &[], &known_path()) };
            println!("{f} -> {v:?} in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
        }
    }
}
