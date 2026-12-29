//! The status in Discord: the picture of the game, with the logo of OpenClip in the corner.
//!
//! Discord on this PC listens at a named pipe. The recorder keeps that connection open, because Discord
//! removes the status when it closes. The address of the game picture comes from the public list of games
//! that Discord has. That list is large, so a short helper process (`openclip.exe --cover`) reads it,
//! one time for each new game, and keeps the address in `openclip-covers.txt`.

use crate::app::{WINDOW_CLASS, WM_APP_COMMAND};
use crate::settings::Settings;
use std::io::{Read, Write};
use std::path::PathBuf;
use crate::queue::{channel, Receiver, RecvError, Sender};
use std::time::Duration;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};

/// "Open Clip" at Discord. Its picture `openclip` is the logo.
const APP: &str = "1533544527766229113";
const LOGO: &str = "openclip";

#[derive(Clone, PartialEq, Debug)]
pub struct Playing {
    pub game: String,
    /// Seconds since 1970.
    pub since: u64,
    /// The address of the picture. Empty = there is none.
    pub cover: String,
}

/// The connection. When it is dropped, Discord removes the status.
pub struct Status(Sender<Option<Playing>>);

impl Status {
    pub fn new() -> Status {
        let (tx, rx) = channel();
        crate::go(move || run(rx));
        Status(tx)
    }

    pub fn show(&self, p: Option<Playing>) {
        let _ = self.0.send(p);
    }
}

fn run(rx: Receiver<Option<Playing>>) {
    let mut want: Option<Playing> = None;
    let mut pipe: Option<std::fs::File> = None;
    loop {
        // Without a new state: look from time to time if Discord started, or started again.
        match rx.recv_timeout(Duration::from_secs(if want.is_some() { 20 } else { 3600 })) {
            Ok(w) => {
                want = w;
                while let Ok(newer) = rx.try_recv() {
                    want = newer;
                }
            }
            Err(RecvError::Empty) => {}
            Err(RecvError::Disconnected) => return,
        }
        let Some(p) = &want else {
            pipe = None;
            continue;
        };
        for _ in 0..2 {
            if pipe.is_none() {
                pipe = connect();
            }
            let Some(f) = &mut pipe else { break };
            if tell(f, p).is_ok() {
                break;
            }
            // Discord is gone or started again.
            pipe = None;
        }
    }
}

/// The name of the game as the title of the status. An older Discord may not allow that and shows "Open Clip".
/// Its answer has the title that it shows. Then the name of the game goes to the first line.
fn tell(f: &mut (impl Read + Write), p: &Playing) -> std::io::Result<()> {
    send(f, 1, &activity(p, true))?;
    if !has_title(&answer(f)?, &p.game) {
        send(f, 1, &activity(p, false))?;
        answer(f)?;
    }
    Ok(())
}

fn has_title(answer: &str, game: &str) -> bool {
    let all = texts(answer.as_bytes());
    let want = short(game);
    !all.iter().any(|t| t.1 == "evt" && t.2 == "ERROR") && all.iter().any(|t| t.1 == "name" && t.2 == want)
}

/// Discord takes at most 128 letters.
fn short(t: &str) -> String {
    t.chars().filter(|c| !c.is_control()).take(120).collect()
}

fn connect() -> Option<std::fs::File> {
    (0..10).find_map(|i| {
        let mut f = std::fs::File::options().read(true).write(true).open(format!("\\\\.\\pipe\\discord-ipc-{i}")).ok()?;
        send(&mut f, 0, &format!("{{\"v\":1,\"client_id\":\"{APP}\"}}")).ok()?;
        answer(&mut f).ok()?;
        Some(f)
    })
}

/// One message: its kind, its length and the text.
fn send(f: &mut impl Write, kind: u32, t: &str) -> std::io::Result<()> {
    let mut b = [kind.to_le_bytes(), (t.len() as u32).to_le_bytes()].concat();
    b.extend_from_slice(t.as_bytes());
    f.write_all(&b)
}

/// Read up to the answer. Discord can ask in between if we are there.
fn answer(f: &mut (impl Read + Write)) -> std::io::Result<String> {
    loop {
        let mut h = [0u8; 8];
        f.read_exact(&mut h)?;
        let n = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
        if n(4) > 1 << 20 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let mut b = vec![0; n(4) as usize];
        f.read_exact(&mut b)?;
        let t = String::from_utf8_lossy(&b).into_owned();
        match n(0) {
            1 => return Ok(t),
            3 => send(f, 4, &t)?,
            _ => return Err(std::io::ErrorKind::ConnectionAborted.into()),
        }
    }
}

fn quote(t: &str) -> String {
    let mut o = String::from("\"");
    for c in short(t).chars() {
        match c {
            '"' | '\\' => o.extend(['\\', c]),
            c => o.push(c),
        }
    }
    o + "\""
}

fn activity(p: &Playing, title: bool) -> String {
    let (game, logo) = (quote(&p.game), "OpenClip");
    let pictures = if p.cover.is_empty() {
        format!("\"large_image\":\"{LOGO}\",\"large_text\":\"{logo}\"")
    } else {
        format!("\"large_image\":{},\"large_text\":{game},\"small_image\":\"{LOGO}\",\"small_text\":\"{logo}\"", quote(&p.cover))
    };
    // The last number tells which text is in the list of friends: 0 = the title, 2 = the first line.
    let words = if title {
        format!("\"name\":{game},\"details\":\"Clipping with OpenClip\",\"status_display_type\":0")
    } else {
        format!("\"details\":{game},\"state\":\"Clipping with OpenClip\"")
    };
    format!(
        "{{\"cmd\":\"SET_ACTIVITY\",\"nonce\":\"1\",\"args\":{{\"pid\":{},\"activity\":{{{words},\"timestamps\":{{\"start\":{}}},\"assets\":{{{pictures}}}}}}}}}",
        std::process::id(),
        p.since
    )
}

// ---------------------------------------------------------------- the pictures

fn file() -> PathBuf {
    Settings::path().with_file_name("openclip-covers.txt")
}

/// The picture of a game, when the file has it.
pub fn cover(game: &str) -> Option<String> {
    let key = crate::games::key(game);
    std::fs::read_to_string(file()).ok()?.lines().rev().find_map(|l| l.split_once('=').filter(|x| x.0 == key).map(|x| x.1.to_string()))
}

/// The helper process: find the picture, write it to the file and tell the recorder.
pub fn helper(game: &str, exe: &str) {
    let Some(url) = find(game, exe) else { return };
    let line = format!("{}={url}\r\n", crate::games::key(game));
    let _ = std::fs::File::options().append(true).create(true).open(file()).and_then(|mut f| f.write_all(line.as_bytes()));
    unsafe {
        if let Ok(h) = FindWindowW(WINDOW_CLASS, None) {
            let _ = PostMessageW(h, WM_APP_COMMAND, WPARAM(crate::app::CMD_COVER), LPARAM(0));
        }
    }
}

/// The helper process: once per week, write the programs of all known games to a small file for `games::judge`.
pub fn save_known() {
    let path = crate::games::known_path();
    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    if age.map_or(false, |a| a.as_secs() < 7 * 24 * 3600) {
        return;
    }
    let Ok(list) = crate::update::load(LIST) else { return };
    let text = known_games(&list);
    // Another form of the list, or an error page: the old file stays.
    if text.lines().count() < 1000 {
        return;
    }
    let new = path.with_extension("new");
    let _ = std::fs::write(&new, text).and_then(|_| std::fs::rename(&new, &path));
}

/// One line for each Windows program of a game: the end of its path, `|`, the name of the game.
/// The list also has tools, for example Krita and 3DMark. They have no theme such as "Action".
fn known_games(list: &[u8]) -> String {
    let mut out = String::new();
    let (mut name, mut theme, mut files) = (String::new(), false, vec![]);
    let (mut file, mut launcher) = (String::new(), false);
    for (depth, key, v) in texts(list) {
        match (depth, key.as_str()) {
            (0, _) => {
                if theme && !name.contains(['|', '\n', '\r']) {
                    files.iter().for_each(|f| out += &format!("{f}|{name}\r\n"));
                }
                (name, theme, files, launcher) = (String::new(), false, vec![], false);
            }
            (2, "name") => name = v,
            (2, "themes") => theme |= v != "Educational",
            (3, "is_launcher") => launcher = v == "true",
            (3, "name") => file = v.to_lowercase().replace('/', "\\"),
            // The last field of a program. ">" is a sign for programs of many games.
            (3, "os") => {
                let common = ["game.exe", "launcher.exe", "client.exe", "start.exe", "main.exe", "app.exe", "nw.exe", "player.exe"].contains(&file.as_str());
                if v == "win32" && !launcher && !common && !file.contains(['>', '|']) && file.ends_with(".exe") {
                    files.push(std::mem::take(&mut file));
                }
                launcher = false;
            }
            _ => {}
        }
    }
    out
}

const LIST: &str = "https://discord.com/api/v10/applications/detectable";

fn find(game: &str, exe: &str) -> Option<String> {
    let list = crate::update::load(LIST).ok()?;
    let g = find_in(&list, game, exe)?;
    // The list does not have the picture of each game, but the page of the game has it.
    let icon = g.icon.or_else(|| {
        let page = crate::update::load(&format!("https://discord.com/api/v10/applications/{}/rpc", g.id)).ok()?;
        texts(&page).into_iter().find(|t| t.0 == 1 && t.1 == "icon").map(|t| t.2)
    });
    let hash = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    icon.filter(|i| hash(i) && hash(&g.id)).map(|i| format!("https://cdn.discordapp.com/app-icons/{}/{i}.png?size=512", g.id))
}

#[derive(Default, Clone, Debug, PartialEq)]
struct Entry {
    id: String,
    icon: Option<String>,
    /// How sure: 3 = the name, 2 = another name of the game, 1 = the program file.
    rank: u32,
}

/// The game with this name, or else the one with this program file.
fn find_in(list: &[u8], game: &str, exe: &str) -> Option<Entry> {
    let want = crate::games::key(game);
    let exe = exe.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase();
    // One program file can belong to many games, for example "game.exe".
    let common = ["game.exe", "launcher.exe", "java.exe", "javaw.exe", "client.exe", "start.exe", ""].contains(&exe.as_str());
    let (mut best, mut now) = (Entry::default(), Entry::default());
    for (depth, key, v) in texts(list) {
        match (depth, key.as_str()) {
            (0, _) => {
                // The end of a game. The one with a picture wins.
                if (now.rank, now.icon.is_some()) > (best.rank, best.icon.is_some()) {
                    best = now;
                }
                now = Entry::default();
            }
            (2, "id") => now.id = v,
            (2, "icon_hash") => now.icon = Some(v),
            (2, "name") if crate::games::key(&v) == want => now.rank = 3,
            (2, "aliases") if crate::games::key(&v) == want => now.rank = now.rank.max(2),
            (3, "name") if !common && v.rsplit('/').next().map_or(false, |f| f.eq_ignore_ascii_case(&exe)) => now.rank = now.rank.max(1),
            _ => {}
        }
    }
    (best.rank > 0 && !best.id.is_empty()).then_some(best)
}

/// All texts in a JSON file: how many `{` and lists around them, their key and the text. A text in a list has the
/// key of the list. (0, "", "") tells that an entry of the outer list ends. This is all that we need of JSON.
fn texts(d: &[u8]) -> Vec<(usize, String, String)> {
    let mut out = vec![];
    // For each open bracket: is it a list, and the last key in it.
    let mut open: Vec<(bool, String)> = vec![];
    let mut i = 0;
    while i < d.len() {
        match d[i] {
            b'{' => open.push((false, String::new())),
            b'[' => {
                let key = open.last().map_or(String::new(), |o| o.1.clone());
                open.push((true, key));
            }
            b'}' | b']' => {
                open.pop();
                if d[i] == b'}' && open.len() <= 1 {
                    out.push((0, String::new(), String::new()));
                }
            }
            b'"' => {
                let (mut t, from) = (vec![], i + 1);
                i = from;
                while i < d.len() && d[i] != b'"' {
                    if d[i] == b'\\' && i + 1 < d.len() {
                        i += 1;
                        if d[i] == b'u' && i + 4 < d.len() {
                            let n = std::str::from_utf8(&d[i + 1..i + 5]).ok().and_then(|h| u32::from_str_radix(h, 16).ok());
                            t.extend(n.and_then(char::from_u32).unwrap_or(' ').to_string().bytes());
                            i += 5;
                            continue;
                        }
                    }
                    t.push(d[i]);
                    i += 1;
                }
                let t = String::from_utf8_lossy(&t).into_owned();
                let is_key = d[(i + 1).min(d.len())..].iter().find(|c| !c.is_ascii_whitespace()) == Some(&b':');
                let depth = open.iter().filter(|o| !o.0).count() + open.first().map_or(false, |o| o.0) as usize;
                if let Some(o) = open.last_mut() {
                    if is_key && !o.0 {
                        o.1 = t;
                    } else {
                        out.push((depth, o.1.clone(), t));
                    }
                }
            }
            // The words `true` and `false`.
            b't' | b'f' => {
                let t = if d[i] == b't' { "true" } else { "false" };
                let depth = open.iter().filter(|o| !o.0).count() + open.first().map_or(false, |o| o.0) as usize;
                out.push((depth, open.last().map_or(String::new(), |o| o.1.clone()), t.into()));
                i += t.len();
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"[{"aliases": ["CS2", "Counter Strike II"], "executables": [{"is_launcher": false, "name": "win64/cs2.exe", "os": "win32"}], "icon_hash": "aa11", "id": "1", "name": "Counter-Strike 2", "themes": ["Action"]},
        {"aliases": [], "executables": [{"name": "game.exe"}], "icon_hash": null, "id": "2", "name": "Say \"Hi\" \u00e9", "third_party_skus": [{"id": "9"}]},
        {"aliases": [], "executables": [{"name": "peak/peak.exe"}], "icon_hash": "cc", "id": "3", "name": "PEAK"}, {"icon_hash": null, "id": "4", "name": "PEAK"}]"#;

    #[test]
    fn finds_the_game() {
        let f = |g: &str, e: &str| find_in(SAMPLE.as_bytes(), g, e).map(|x| (x.id, x.icon));
        let is = |id: &str, icon: Option<&str>| Some((id.to_string(), icon.map(String::from)));
        assert_eq!(f("Counter-Strike 2", ""), is("1", Some("aa11")));
        assert_eq!(f("cs2", ""), is("1", Some("aa11")));
        assert_eq!(f("Something", "C:\\x\\CS2.exe"), is("1", Some("aa11")));
        assert_eq!(f("Say \"hi\" é", ""), is("2", None));
        assert_eq!(f("Something", "D:\\game.exe"), None);
        // Two games with one name: the one with a picture.
        assert_eq!(f("Peak", ""), is("3", Some("cc")));
        assert_eq!(f("Nothing", "nothing.exe"), None);
        assert_eq!(texts(br#"{"id":"5","icon":"ab","bot":{"icon":"no"}}"#)[1], (1, "icon".into(), "ab".into()));
    }

    #[test]
    fn known_games_only() {
        let l = r#"[{"executables": [{"is_launcher": true, "name": "riotclient.exe", "os": "win32"}, {"is_launcher": false, "name": "Win64/VALORANT.exe", "os": "win32"}, {"is_launcher": false, "name": "val.app", "os": "darwin"}], "id": "1", "name": "VALORANT", "overlay": true, "themes": ["Action", "Fantasy"]},
            {"executables": [{"is_launcher": false, "name": "bin/krita.exe", "os": "win32"}], "id": "2", "name": "Krita", "themes": []},
            {"executables": [{"is_launcher": false, "name": "game.exe", "os": "win32"}, {"is_launcher": false, "name": ">hl2.exe", "os": "win32"}, {"is_launcher": false, "name": "two/game.exe", "os": "win32"}], "id": "3", "name": "Two", "themes": ["Party"]}]"#;
        assert_eq!(known_games(l.as_bytes()), "win64\\valorant.exe|VALORANT\r\ntwo\\game.exe|Two\r\n");
    }

    /// The real list, from a file: OPENCLIP_TEST_LIST. The result goes to the place where OpenClip looks for it.
    #[test]
    #[ignore]
    fn real_known_games() {
        let t = std::time::Instant::now();
        let text = known_games(&std::fs::read(std::env::var("OPENCLIP_TEST_LIST").unwrap()).unwrap());
        println!("{} programs, {} bytes, {} ms", text.lines().count(), text.len(), t.elapsed().as_millis());
        std::fs::write(crate::games::known_path(), text).unwrap();
    }

    /// Needs the internet: load the list as the helper process does.
    #[test]
    #[ignore]
    fn real_download() {
        let path = crate::games::known_path();
        let _ = std::fs::remove_file(&path);
        save_known();
        println!("{} programs", std::fs::read_to_string(&path).unwrap().lines().count());
    }

    #[test]
    fn message_is_right() {
        let p = Playing { game: "Say \"Hi\"\n".into(), since: 5, cover: "https://x/y.png".into() };
        let t = activity(&p, true);
        let all = texts(t.as_bytes());
        let get = |k: &str| all.iter().find(|x| x.1 == k).map(|x| x.2.clone()).unwrap_or_default();
        assert_eq!((get("name").as_str(), get("large_image").as_str(), get("small_image").as_str()), ("Say \"Hi\"", "https://x/y.png", LOGO));
        assert_eq!(t.matches('{').count(), t.matches('}').count());
        assert_eq!(get("details"), "Clipping with OpenClip");
        // Discord sends back what it shows.
        assert!(has_title(r#"{"cmd":"SET_ACTIVITY","data":{"name":"Say \"Hi\"","type":0},"evt":null}"#, &p.game));
        assert!(!has_title(r#"{"cmd":"SET_ACTIVITY","data":{"name":"Open Clip","type":0},"evt":null}"#, &p.game));
        assert!(!has_title(r#"{"cmd":"SET_ACTIVITY","data":{"code":4000,"message":"name"},"evt":"ERROR"}"#, &p.game));
        let old = activity(&p, false);
        assert!(old.contains(r#""details":"Say \"Hi\"","state":"Clipping with OpenClip""#) && !old.contains("\"name\""));
        let none = activity(&Playing { cover: String::new(), ..p }, true);
        assert!(none.contains("\"large_image\":\"openclip\"") && !none.contains("small_image"));
    }

    /// Needs the internet: the picture of each game in OPENCLIP_TEST_GAMES, with `;` between them.
    #[test]
    #[ignore]
    fn real_covers() {
        for g in std::env::var("OPENCLIP_TEST_GAMES").unwrap().split(';') {
            println!("{g}: {:?}", find(g, ""));
        }
    }

    /// Needs Discord on this PC. Only the greeting: no status appears.
    #[test]
    #[ignore]
    fn real_greeting() {
        assert!(connect().is_some());
    }

    /// Needs Discord on this PC. The status is visible to the friends of the user for a moment.
    #[test]
    #[ignore]
    fn real_status() {
        let mut f = connect().expect("Discord does not answer");
        let p = Playing { game: "Rocket League".into(), since: 1_700_000_000, cover: "https://cdn.discordapp.com/app-icons/356877880938070016/a74899a5190c48a3e6ce9f8d2eaff348.png?size=512".into() };
        send(&mut f, 1, &activity(&p, true)).unwrap();
        println!("{}", answer(&mut f).unwrap());
    }
}
