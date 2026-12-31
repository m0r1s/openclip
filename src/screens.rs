//! The screens of this PC, and the choice of the screen that OpenClip records.

use windows::core::PCWSTR;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{HWND, LUID, POINT, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow, IsWindowVisible, IsZoomed};
use std::time::{Duration, Instant};

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Screen {
    /// The name that Windows uses inside, for example `\\.\DISPLAY2`. It can change after a new start.
    pub name: String,
    /// The monitor and its socket. This stays the same, so the settings keep it.
    pub id: String,
    /// For people: "DELL U2720Q". Can be empty.
    pub model: String,
    /// Left, top, width and height on the Windows desktop, in pixels.
    pub at: (i32, i32, i32, i32),
    pub hz: u32,
}

impl Screen {
    pub fn number(&self) -> &str {
        self.name.trim_start_matches(|c: char| !c.is_ascii_digit())
    }
}

fn text(w: &[u16]) -> String {
    String::from_utf16_lossy(&w[..w.iter().position(|c| *c == 0).unwrap_or(w.len())])
}

/// The ways from the graphics cards to the screens that are on.
unsafe fn paths() -> Vec<DISPLAYCONFIG_PATH_INFO> {
    let (mut np, mut nm) = (0, 0);
    if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() {
        return vec![];
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
    if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None).is_err() {
        return vec![];
    }
    paths.truncate(np as usize);
    paths
}

fn head(kind: DISPLAYCONFIG_DEVICE_INFO_TYPE, size: usize, card: LUID, id: u32) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER { r#type: kind, size: size as u32, adapterId: card, id }
}

/// The name of the screen at the end of this way.
unsafe fn name_of(p: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut s = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    s.header = head(DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, std::mem::size_of_val(&s), p.sourceInfo.adapterId, p.sourceInfo.id);
    (DisplayConfigGetDeviceInfo(&mut s.header) == 0).then(|| text(&s.viewGdiDeviceName))
}

/// All screens that are on, in the order of their numbers.
pub fn list() -> Vec<Screen> {
    unsafe {
        let mut v: Vec<Screen> = vec![];
        for p in &paths() {
            let Some(name) = name_of(p) else { continue };
            let mut t = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            t.header = head(DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, std::mem::size_of_val(&t), p.targetInfo.adapterId, p.targetInfo.id);
            let _ = DisplayConfigGetDeviceInfo(&mut t.header);
            // Two monitors with the same picture are one screen.
            let Some(at) = place(&name).filter(|_| !v.iter().any(|x| x.name == name)) else { continue };
            let r = p.targetInfo.refreshRate;
            let hz = (r.Numerator as f64 / r.Denominator.max(1) as f64).round() as u32;
            // Some virtual screens have no path. An empty id would mean "automatic".
            let id = Some(text(&t.monitorDevicePath)).filter(|p| !p.is_empty()).unwrap_or(name.clone());
            v.push(Screen { id, model: text(&t.monitorFriendlyDeviceName), name, at, hz });
        }
        let nr = |s: &Screen| s.number().parse::<u32>().unwrap_or(99);
        crate::order::sort(&mut v, |a, b| nr(a) < nr(b));
        v
    }
}

/// The size that this screen was made for, not turned. None: it does not say so.
pub fn native(name: &str) -> Option<(u32, u32)> {
    unsafe {
        let p = paths().into_iter().find(|p| name_of(p).as_deref() == Some(name))?;
        let mut m = DISPLAYCONFIG_TARGET_PREFERRED_MODE::default();
        m.header = head(DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE, std::mem::size_of_val(&m), p.targetInfo.adapterId, p.targetInfo.id);
        (DisplayConfigGetDeviceInfo(&mut m.header) == 0 && m.width > 0 && m.height > 0).then_some((m.width, m.height))
    }
}

/// The screen with this window: its name, and its size as the user sees it.
pub unsafe fn size_at(h: isize) -> (String, (u32, u32)) {
    let i = info(MonitorFromWindow(HWND(h as *mut _), MONITOR_DEFAULTTOPRIMARY));
    let m = i.monitorInfo.rcMonitor;
    (text(&i.szDevice), ((m.right - m.left) as u32, (m.bottom - m.top) as u32))
}

/// Where a screen is, turned as the user sees it.
unsafe fn place(name: &str) -> Option<(i32, i32, i32, i32)> {
    let n = crate::app::wide(name);
    let mut d = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    if !EnumDisplaySettingsW(PCWSTR(n.as_ptr()), ENUM_CURRENT_SETTINGS, &mut d).as_bool() {
        return None;
    }
    let p = d.Anonymous1.Anonymous2.dmPosition;
    Some((p.x, p.y, d.dmPelsWidth as i32, d.dmPelsHeight as i32))
}

unsafe fn info(m: HMONITOR) -> MONITORINFOEXW {
    let mut i = MONITORINFOEXW::default();
    i.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let _ = GetMonitorInfoW(m, &mut i as *mut _ as *mut MONITORINFO);
    i
}

/// The name of the screen that shows this window.
pub unsafe fn of(h: HWND) -> String {
    text(&info(MonitorFromWindow(h, MONITOR_DEFAULTTOPRIMARY)).szDevice)
}

/// The name of the screen that shows this window. None: it is closed or minimized.
pub unsafe fn shows(h: isize) -> Option<String> {
    let h = HWND(h as *mut _);
    (!h.is_invalid() && IsWindow(h).as_bool() && IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool()).then(|| of(h))
}

/// The screen with this name without the taskbar, and its monitor. Else the main screen.
pub unsafe fn work_area(name: &str) -> (RECT, HMONITOR) {
    let main = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
    let m = list().iter().find(|s| s.name == name).map_or(main, |s| {
        MonitorFromPoint(POINT { x: s.at.0 + s.at.2 / 2, y: s.at.1 + s.at.3 / 2 }, MONITOR_DEFAULTTOPRIMARY)
    });
    (info(m).monitorInfo.rcWork, m)
}

/// Windows that say nothing about where the user works: the desktop, the taskbar, and the popup and the menu of OpenClip.
unsafe fn counts(h: HWND) -> bool {
    let c = crate::only::class_of(h.0 as isize);
    !c.is_empty() && !["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "XamlExplorerHostIslandWindow", "MultitaskingViewFrame", "ForegroundStaging"].contains(&c.as_str()) && (!c.starts_with("openclip_") || c == "openclip_ui")
}

/// The window fills its screen as a game does. A maximized window does not count.
pub unsafe fn covers(h: HWND) -> bool {
    let mut r = RECT::default();
    let m = info(MonitorFromWindow(h, MONITOR_DEFAULTTOPRIMARY)).monitorInfo.rcMonitor;
    !IsZoomed(h).as_bool() && GetWindowRect(h, &mut r).is_ok() && r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
}

/// The automatic choice: the screen with the active window. A game wins at once, and it keeps its screen
/// for `AWAY` after the user went to another window, for example to a chat.
#[derive(Default)]
pub struct Follow {
    now: String,
    next: String,
    /// When the user left the game.
    left: Option<Instant>,
}

const AWAY: Duration = Duration::from_secs(20);

impl Follow {
    /// `front` is the window in front, `game` the window of the last game, or 0.
    /// `sure` = the user is in this window for a second. Else the next look must see the same screen again.
    pub unsafe fn look(&mut self, front: isize, game: isize, sure: bool) -> String {
        let h = |v: isize| HWND(v as *mut _);
        let g = shows(game);
        let f = (front != 0 && counts(h(front)) && !IsIconic(h(front)).as_bool()).then(|| of(h(front)));
        self.choose(f, g, front == game, sure, Instant::now())
    }

    fn choose(&mut self, front: Option<String>, game: Option<String>, playing: bool, sure: bool, t: Instant) -> String {
        if let Some(g) = game {
            let left = if playing { None } else { Some(*self.left.get_or_insert(t)) };
            self.left = left;
            if left.map_or(true, |l| t.duration_since(l) < AWAY) {
                self.now = g;
                self.next.clear();
                return self.now.clone();
            }
        } else {
            self.left = None;
        }
        if let Some(s) = front {
            if s == self.now {
                self.next.clear();
            } else if sure || self.now.is_empty() || self.next == s {
                self.now = s;
                self.next.clear();
            } else {
                self.next = s;
            }
        }
        self.now.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_the_user() {
        let (mut f, start) = (Follow::default(), Instant::now());
        // Seconds, the screen of the window in front, the one of the game, the game is in front, sure.
        let mut go = |t: u64, front: &str, game: &str, playing: bool, sure: bool| {
            let o = |s: &str| (!s.is_empty()).then(|| s.to_string());
            f.choose(o(front), o(game), playing, sure, start + Duration::from_secs(t))
        };
        assert_eq!(go(0, "", "", false, false), "");
        assert_eq!(go(0, "1", "", false, false), "1");
        // The user stays in a window on screen 2: at once.
        assert_eq!(go(1, "2", "", false, true), "2");
        // A window that was moved: the second look is sure enough. The desktop in between does not matter.
        assert_eq!([go(2, "3", "", false, false), go(4, "", "", false, false), go(6, "3", "", false, false)], ["2", "2", "3"]);
        // A game wins at once, and it keeps its screen while the user is in a chat for a short time.
        assert_eq!([go(8, "1", "1", true, false), go(10, "3", "1", false, true), go(28, "3", "1", false, false)], ["1"; 3]);
        // Back in the game: the time starts again.
        assert_eq!([go(29, "1", "1", true, false), go(40, "3", "1", false, true), go(58, "3", "1", false, false)], ["1"; 3]);
        // The game is only open in the background: follow the user.
        assert_eq!([go(61, "3", "1", false, false), go(63, "3", "1", false, false), go(65, "2", "1", false, true)], ["1", "3", "2"]);
        assert_eq!(go(66, "1", "1", true, false), "1");
        // The game is closed.
        assert_eq!(go(70, "3", "", false, true), "3");
    }

    /// The real screens of this PC.
    #[test]
    fn real_screens() {
        let v = list();
        println!("{v:#?}");
        for s in &v {
            assert!(!s.id.is_empty() && s.at.2 > 0 && s.name.starts_with("\\\\.\\DISPLAY"));
            unsafe { assert!(work_area(&s.name).0.left >= s.at.0) };
            println!("{} was made for {:?}", s.name, native(&s.name));
        }
    }
}
