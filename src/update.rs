//! Is there a newer version on GitHub? And how it comes to this PC.
//! The recorder never runs this code: the window and a short helper process (`openclip.exe --update`) do.
//! Nothing about the user or the PC is sent. The question is only: what is the newest release?

use crate::app::{wide, WINDOW_CLASS, WM_APP_COMMAND, WM_APP_EVENT};
use crate::settings::Settings;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::core::{w, Error, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::System::Threading::{GetExitCodeProcess, TerminateProcess, WaitForSingleObject, INFINITE};
use windows::Win32::UI::WindowsAndMessaging::*;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The place of the releases. A test build can take another one.
const PLACE: &str = match option_env!("OPENCLIP_UPDATE_URL") {
    Some(u) => u,
    None => "https://github.com/m0r1s/openclip/releases",
};
/// The program has 1.4 MB. A much larger answer is wrong.
const MOST: usize = 64 << 20;

/// Locked while files change their place. The window takes it before it ends.
pub static FILES: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// What the window knows about a new version.
#[derive(Clone, PartialEq, Debug)]
pub enum State {
    /// Nobody asked yet.
    Unknown,
    Asking,
    Newest,
    /// No answer.
    Failed,
    New(String),
    /// It comes: which one, and how much of it is here.
    Loading(String, f32),
}

impl State {
    /// The new version, also while it comes.
    pub fn version(&self) -> Option<&str> {
        match self {
            State::New(v) | State::Loading(v, _) => Some(v),
            _ => None,
        }
    }
}

fn numbers(v: &str) -> Option<[u32; 3]> {
    let mut n = v.split('.').map(|p| p.parse().ok());
    let v = [n.next()??, n.next()??, n.next()??];
    n.next().is_none().then_some(v)
}

/// The version at the end of `.../releases/tag/v1.2.3`, when it is newer than `now`.
fn newer(url: &str, now: &str) -> Option<String> {
    let v = url.rsplit_once("/tag/v")?.1;
    (numbers(v)? > numbers(now)?).then(|| v.to_string())
}

/// A handle of WinHTTP that closes itself.
struct Net(*mut core::ffi::c_void);

impl Net {
    fn new(h: *mut core::ffi::c_void) -> Result<Net> {
        if h.is_null() { Err(Error::from_win32()) } else { Ok(Net(h)) }
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

/// Ask for `url`. Returns the address after all redirects, and the content when `step` is there.
/// WinHTTP checks the certificate, and never goes from https to http.
unsafe fn get(url: &str, step: Option<&dyn Fn(f32)>) -> Result<(String, Vec<u8>)> {
    ask(url, step, false)
}

/// Load a page. It may come packed and without its length.
pub fn load(url: &str) -> Result<Vec<u8>> {
    unsafe { ask(url, Some(&|_| {}), true).map(|r| r.1) }
}

unsafe fn ask(url: &str, step: Option<&dyn Fn(f32)>, packed: bool) -> Result<(String, Vec<u8>)> {
    let (secure, rest) = match url.strip_prefix("https://") {
        Some(r) => (true, r),
        None => (false, url.strip_prefix("http://").ok_or(E_INVALIDARG)?),
    };
    let (host, path) = rest.split_once('/').ok_or(E_INVALIDARG)?;
    let (host, port) = host.split_once(':').map_or((host, if secure { 443 } else { 80 }), |(h, p)| (h, p.parse().unwrap_or(0)));
    let (host, path) = (wide(host), wide(&format!("/{path}")));
    // The older ways to find a proxy are not needed since Windows 8.1.
    let net = Net::new(WinHttpOpen(w!("OpenClip"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0))?;
    WinHttpSetTimeouts(net.0, 10_000, 10_000, 10_000, 15_000)?;
    let con = Net::new(WinHttpConnect(net.0, PCWSTR(host.as_ptr()), port, 0))?;
    let flags = if secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
    let verb = if step.is_some() { w!("GET") } else { w!("HEAD") };
    let req = Net::new(WinHttpOpenRequest(con.0, verb, PCWSTR(path.as_ptr()), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), flags))?;
    if packed {
        let _ = WinHttpSetOption(Some(req.0), WINHTTP_OPTION_DECOMPRESSION, Some(&(WINHTTP_DECOMPRESSION_FLAG_GZIP | WINHTTP_DECOMPRESSION_FLAG_DEFLATE).to_le_bytes()));
    }
    WinHttpSendRequest(req.0, None, None, 0, 0, 0)?;
    WinHttpReceiveResponse(req.0, std::ptr::null_mut())?;
    let number = |what: u32| {
        let (mut v, mut n) = (0u32, 4u32);
        WinHttpQueryHeaders(req.0, what | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(&mut v as *mut _ as *mut _), &mut n, std::ptr::null_mut()).map(|_| v)
    };
    if number(WINHTTP_QUERY_STATUS_CODE)? != 200 {
        return Err(E_FAIL.into());
    }
    let mut buf = [0u16; 2048];
    let mut n = std::mem::size_of_val(&buf) as u32;
    WinHttpQueryOption(req.0, WINHTTP_OPTION_URL, Some(buf.as_mut_ptr() as *mut _), &mut n)?;
    let last = String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(0)]);
    let mut out = vec![];
    if let Some(step) = step {
        let all = if packed { MOST } else { number(WINHTTP_QUERY_CONTENT_LENGTH)? as usize };
        if all > MOST {
            return Err(E_FAIL.into());
        }
        out.reserve(all);
        let mut part = vec![0u8; 32 << 10];
        loop {
            let mut n = 0;
            WinHttpReadData(req.0, part.as_mut_ptr() as *mut _, part.len() as u32, &mut n)?;
            if n == 0 {
                break;
            }
            out.extend(&part[..n as usize]);
            if out.len() > all {
                return Err(E_FAIL.into());
            }
            step(out.len() as f32 / all as f32);
        }
        // The connection ended too early.
        if out.len() != all && !packed {
            return Err(E_FAIL.into());
        }
    }
    Ok((last, out))
}

/// Ask GitHub for the newest release. It answers with a redirect to `.../tag/v1.2.3`.
pub fn look() -> State {
    match unsafe { get(&format!("{PLACE}/latest"), None) } {
        Ok((url, _)) => newer(&url, VERSION).map_or(State::Newest, State::New),
        Err(e) => {
            crate::log::note(format!("No answer from GitHub about updates: {e}"));
            State::Failed
        }
    }
}

/// The program file, the new one next to it, and the old one after the change.
fn files() -> Option<[PathBuf; 3]> {
    let exe = crate::app::exe().ok()?;
    let stem = exe.file_stem()?.to_string_lossy().into_owned();
    Some([exe.clone(), exe.with_file_name(format!("{stem}-update.exe")), exe.with_file_name(format!("{stem}-before-update.exe"))])
}

/// Start the new file once: does it run on this PC, and is it the right version?
fn runs(file: &Path, version: &str) -> bool {
    let Ok(p) = crate::app::start(file, &["--is".as_ref(), version.as_ref()]) else { return false };
    unsafe {
        let mut code = 1;
        // The first start can wait for a virus scanner.
        if WaitForSingleObject(p, 60_000) == WAIT_OBJECT_0 {
            let _ = GetExitCodeProcess(p, &mut code);
        } else {
            let _ = TerminateProcess(p, 1);
            WaitForSingleObject(p, INFINITE);
        }
        let _ = CloseHandle(p);
        code == 0
    }
}

/// Put `new` in the place of `exe`. Windows can rename a program that runs. After an error the old one is back.
fn swap(exe: &Path, new: &Path, old: &Path) -> std::io::Result<()> {
    let _files = FILES.lock();
    let _ = std::fs::remove_file(old);
    std::fs::rename(exe, old)?;
    std::fs::rename(new, exe).map_err(|e| {
        let _ = std::fs::rename(old, exe);
        e
    })
}

/// Load the version, check it and put it in the place of this program. True when it is there.
pub fn install(version: &str, step: &dyn Fn(f32)) -> bool {
    let Some([exe, new, old]) = files() else { return false };
    let all = || -> std::result::Result<(), String> {
        let (_, data) = unsafe { get(&format!("{PLACE}/download/v{version}/openclip.exe"), Some(step)) }.map_err(|e| format!("download: {e}"))?;
        if !data.starts_with(b"MZ") {
            return Err("the download is no program".into());
        }
        std::fs::write(&new, data).map_err(|e| format!("write the file: {e}"))?;
        if !runs(&new, version) {
            return Err("the new program does not start here".into());
        }
        swap(&exe, &new, &old).map_err(|e| format!("change the files: {e}"))
    };
    let done = all();
    match &done {
        Ok(_) => crate::log::note(format!("Updated from {VERSION} to {version}")),
        Err(e) => {
            let _ = std::fs::remove_file(&new);
            crate::log::fault(format!("Update to {version} not possible, {e}"));
        }
    }
    done.is_ok()
}

/// Remove the old file of an update. That works only after its last process is gone.
/// `all` = also a new file that did not get ready. Only for the window: it makes that file.
pub fn clean(all: bool) {
    if let Some([_, new, old]) = files() {
        let _ = std::fs::remove_file(old);
        if all {
            let _ = std::fs::remove_file(new);
        }
    }
}

/// After `install`, when the window is closed: end the old recorder, start the new one and the window.
/// `state` is the last state of the recorder. One that did not run is not started, and a paused one stays paused.
pub fn restart(state: isize) {
    unsafe {
        let find = || FindWindowW(WINDOW_CLASS, None).ok().filter(|h| !h.is_invalid());
        if let Some(h) = find() {
            let _ = PostMessageW(h, WM_APP_COMMAND, WPARAM(crate::app::CMD_QUIT), LPARAM(0));
            let t = Instant::now();
            while find().is_some() && t.elapsed() < crate::app::LAST_SAVE {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    if state != 0 {
        let paused: &[_] = &["--paused".as_ref()];
        crate::app::again(if state == crate::app::PAUSED { paused } else { &[] });
    }
    crate::app::again(&["--ui".as_ref(), "--updated".as_ref()]);
}

/// The helper process of the recorder, once per day. A popup tells about each new version one time.
pub fn helper() {
    clean(false);
    let State::New(v) = look() else { return };
    let mut s = Settings::load();
    let first = s.told != v;
    if first {
        s.told = v.clone();
        let _ = s.save();
    }
    unsafe {
        // An open window shows its button now.
        if let Ok(h) = FindWindowW(crate::app::UI_CLASS, None) {
            let _ = PostMessageW(h, WM_APP_EVENT, WPARAM(4), LPARAM(0));
        }
    }
    if first {
        crate::toast::run("update", Some(v.into()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn versions() {
        let at = |v: &str| format!("https://github.com/m0r1s/openclip/releases/tag/v{v}");
        assert_eq!(newer(&at("0.2.0"), "0.1.0").as_deref(), Some("0.2.0"));
        assert_eq!(newer(&at("0.10.0"), "0.9.1").as_deref(), Some("0.10.0"));
        for v in ["0.1.0", "0.0.9", "1.0", "1.0.0-beta", "1.2.3.4", "1.0.0/../x"] {
            assert_eq!(newer(&at(v), "0.1.0"), None, "{v}");
        }
        // Without a release GitHub goes to the empty list.
        assert_eq!(newer("https://github.com/m0r1s/openclip/releases", "0.1.0"), None);
    }

    #[test]
    fn swap_and_back() {
        let d = std::env::temp_dir().join(format!("openclip-swap-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let [exe, new, old] = ["a.exe", "a-update.exe", "a-before-update.exe"].map(|n| d.join(n));
        std::fs::write(&exe, "1").unwrap();
        // No new file: the old one must be back.
        assert!(swap(&exe, &new, &old).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"1");
        std::fs::write(&new, "2").unwrap();
        swap(&exe, &new, &old).unwrap();
        assert_eq!((std::fs::read(&exe).unwrap(), std::fs::read(&old).unwrap()), (b"2".to_vec(), b"1".to_vec()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A small server: a redirect, a whole file, a file that ends too early, and an error.
    #[test]
    fn downloads() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut s = s.unwrap();
                let mut b = [0; 4096];
                let n = s.read(&mut b).unwrap_or(0);
                let q = String::from_utf8_lossy(&b[..n]).into_owned();
                let a = match q.split(' ').nth(1).unwrap_or("") {
                    "/latest" => "302 Found\r\nLocation: /tag/v9.8.7\r\nContent-Length: 0\r\n\r\n",
                    "/tag/v9.8.7" => "200 OK\r\nContent-Length: 5\r\n\r\n",
                    "/file" => "200 OK\r\nContent-Length: 5\r\n\r\nhello",
                    "/short" => "200 OK\r\nContent-Length: 9\r\n\r\nhello",
                    _ => "404 Not Found\r\nContent-Length: 0\r\n\r\n",
                };
                let _ = s.write_all(format!("HTTP/1.1 {}", a.replacen("\r\n", "\r\nConnection: close\r\n", 1)).as_bytes());
            }
        });
        unsafe {
            assert_eq!(newer(&get(&format!("{at}/latest"), None).unwrap().0, VERSION).as_deref(), Some("9.8.7"));
            let last = std::cell::Cell::new(0.0);
            assert_eq!(get(&format!("{at}/file"), Some(&|x| last.set(x))).unwrap().1, b"hello");
            assert_eq!(last.get(), 1.0);
            assert!(get(&format!("{at}/short"), Some(&|_| {})).is_err());
            assert!(get(&format!("{at}/none"), None).is_err());
        }
    }

    /// Needs the internet.
    #[test]
    #[ignore]
    fn ask_github() {
        println!("{:?}", look());
        unsafe { println!("a public project: {:?}", get("https://github.com/BurntSushi/ripgrep/releases/latest", None).map(|r| r.0)) };
    }
}
