//! "Only the game", the second way: which part of the screen shows the game, and which windows lie over it.
//!
//! This is only for games with the screen for themselves, and for a PC where the first way (mirror.rs) does not work.
//! Windows gives the picture of the whole screen. So each picture needs the answer to two questions: where is the
//! game, and what is on top of it? The capture then takes only the part with the game, and paints the other windows
//! black. When too much is hidden, the last picture of the game stays.

use std::time::{Duration, Instant};
use windows::Win32::Foundation::{SetLastError, ERROR_INVALID_WINDOW_HANDLE, HWND, POINT, RECT, WIN32_ERROR};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Left, top, right, bottom.
pub type Area = [i32; 4];

pub fn both(a: Area, b: Area) -> Area {
    [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]
}

fn size(a: Area) -> i64 {
    (a[2] - a[0]).max(0) as i64 * (a[3] - a[1]).max(0) as i64
}

/// What the picture shows. All places count from the left upper corner of the screen.
#[derive(Clone, PartialEq, Debug)]
pub struct View {
    pub crop: Area,
    /// The windows over the game.
    pub covers: Vec<Area>,
}

/// Why there is no picture of the game.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Hidden {
    /// No game runs, or its window is minimized, on another screen or very small.
    Away,
    /// The window came, moved or changed its size just now.
    Moves,
    /// This window lies over the game.
    Covered(isize),
}

/// Windows shows a window that goes away for some more pictures: it fades out. So its place stays black for this time.
/// A game window that comes back grows from the taskbar. It must also stand still for this time.
pub const CALM: Duration = Duration::from_millis(300);

/// Windows have an edge of 7 pixels that nobody sees. A hidden taskbar leaves a line of 2 pixels.
const EDGE: i32 = 8;

/// More windows than this over the game are too many for boxes.
const BOXES: usize = 12;

struct Cover {
    window: isize,
    now: Area,
    /// All places of the last moment. A picture can be older than the place of the window.
    all: Area,
    moved: Instant,
    seen: Instant,
}

#[derive(Default)]
pub struct Eye {
    game: isize,
    place: Area,
    since: Option<Instant>,
    covers: Vec<Cover>,
    above: Vec<(isize, Area)>,
}

impl Eye {
    /// Look at the windows now. `screen` is the place of the recorded screen.
    pub unsafe fn look(&mut self, game: isize, screen: Area) -> Result<View, Hidden> {
        let h = HWND(game as *mut _);
        let place = if game == 0 { None } else { place_of(h) };
        let mut above = std::mem::take(&mut self.above);
        // A window that closes during the look breaks the list. Then look again.
        let whole = place.map_or(true, |p| (0..3).any(|_| windows_over(h, both(p, screen), &mut above)));
        let r = if whole { self.judge(game, place, &above, screen, Instant::now()) } else { Err(Hidden::Moves) };
        self.above = above;
        r
    }

    fn judge(&mut self, game: isize, place: Option<Area>, above: &[(isize, Area)], screen: Area, t: Instant) -> Result<View, Hidden> {
        let Some(place) = place else {
            (self.since, self.game) = (None, 0);
            self.covers.clear();
            return Err(Hidden::Away);
        };
        if self.since.is_none() || (game, place) != (self.game, self.place) {
            (self.game, self.place, self.since) = (game, place, Some(t));
        }
        for &(window, at) in above {
            match self.covers.iter_mut().find(|c| c.window == window) {
                Some(c) => {
                    c.seen = t;
                    if c.now != at {
                        c.all = [c.all[0].min(at[0]), c.all[1].min(at[1]), c.all[2].max(at[2]), c.all[3].max(at[3])];
                        (c.now, c.moved) = (at, t);
                    } else if t - c.moved >= CALM {
                        c.all = at;
                    }
                }
                None => self.covers.push(Cover { window, now: at, all: at, moved: t, seen: t }),
            }
        }
        self.covers.retain(|c| t - c.seen < CALM);

        let crop = both(place, screen);
        let (w, h) = (crop[2] - crop[0], crop[3] - crop[1]);
        // A start window, or a game that is nearly out of the screen. The graphics card cannot make it very much larger.
        if w < 200 || h < 150 || w * 7 < screen[2] - screen[0] || h * 7 < screen[3] - screen[1] {
            return Err(Hidden::Away);
        }
        if t - self.since.unwrap() < CALM {
            return Err(Hidden::Moves);
        }
        let on: Vec<(isize, Area)> = self.covers.iter().map(|c| (c.window, both(c.all, crop))).filter(|c| size(c.1) > 0).collect();
        if on.len() > BOXES || on.iter().map(|c| size(c.1)).sum::<i64>() * 3 >= size(crop) {
            return Err(Hidden::Covered(on.iter().max_by_key(|c| size(c.1)).map_or(0, |c| c.0)));
        }
        let here = |a: Area| [a[0] - screen[0], a[1] - screen[1], a[2] - screen[0], a[3] - screen[1]];
        Ok(View { crop: here(crop), covers: on.into_iter().map(|c| here(c.1)).collect() })
    }
}

/// The class of a window, for the log.
pub unsafe fn class_of(h: isize) -> String {
    let mut b = [0u16; 64];
    let n = GetClassNameW(HWND(h as *mut _), &mut b).max(0) as usize;
    String::from_utf16_lossy(&b[..n])
}

/// Windows can keep a window open and not show it, for example on another virtual desktop.
unsafe fn cloaked(h: HWND) -> bool {
    let mut v = 0u32;
    DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut v as *mut _ as *mut _, 4).is_ok() && v != 0
}

/// The picture of the game without the title bar and the frame. None: it is not on any screen.
pub unsafe fn place_of(h: HWND) -> Option<Area> {
    if !IsWindow(h).as_bool() || !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() || cloaked(h) {
        return None;
    }
    let (mut r, mut p) = (RECT::default(), POINT::default());
    GetClientRect(h, &mut r).ok()?;
    ClientToScreen(h, &mut p).as_bool().then_some([p.x, p.y, p.x + r.right, p.y + r.bottom])
}

/// All windows over the game that hide a part of `place`. False: the list is not complete.
///
/// This runs for each picture. The first checks read memory that Windows shares with each program, so they cost
/// nearly nothing. `disableWindowFiltering` in the manifest is necessary: else the start menu, the messages of Windows
/// and Alt+Tab are not in the list.
unsafe fn windows_over(game: HWND, place: Area, out: &mut Vec<(isize, Area)>) -> bool {
    out.clear();
    let mut own = 0;
    GetWindowThreadProcessId(game, Some(&mut own));
    let mut h = game;
    for _ in 0..5000 {
        SetLastError(WIN32_ERROR(0));
        h = match GetWindow(h, GW_HWNDPREV) {
            Ok(p) if !p.is_invalid() => p,
            Ok(_) => return true,
            Err(e) => return e.code() != ERROR_INVALID_WINDOW_HANDLE.to_hresult(),
        };
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            continue;
        }
        let mut r = RECT::default();
        if GetWindowRect(h, &mut r).is_err() {
            continue;
        }
        let at = [r.left, r.top, r.right, r.bottom];
        let part = both(at, place);
        if part[2] - part[0] > EDGE && part[3] - part[1] > EDGE && hides(h, part, place, own) {
            out.push((h.0 as isize, at));
        }
    }
    false
}

/// Can the user see this window over the game? Overlays of a game belong to the picture, for example a frame counter.
unsafe fn hides(h: HWND, part: Area, place: Area, own: u32) -> bool {
    let style = GetWindowLongW(h, GWL_EXSTYLE) as u32;
    let has = |s: WINDOW_EX_STYLE| style & s.0 != 0;
    // Clicks go through it.
    if has(WS_EX_LAYERED) && has(WS_EX_TRANSPARENT) || cloaked(h) {
        return false;
    }
    let mut pid = 0;
    GetWindowThreadProcessId(h, Some(&mut pid));
    if pid == own {
        return false;
    }
    // Windows leaves it out of the picture of the screen.
    let mut out = 0;
    if GetWindowDisplayAffinity(h, &mut out).is_ok() && out == WDA_EXCLUDEFROMCAPTURE.0 {
        return false;
    }
    if has(WS_EX_LAYERED) {
        let (mut alpha, mut flags) = (255u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
        if GetLayeredWindowAttributes(h, None, Some(&mut alpha), Some(&mut flags)).is_ok() && flags.0 & LWA_ALPHA.0 != 0 && alpha == 0 {
            return false;
        }
        // An empty layer over the full game, for example the one of a chat program. Without this rule such a program
        // would stop all clips. The view of Alt+Tab is no such layer.
        if has(WS_EX_NOACTIVATE) && size(part) * 10 >= size(place) * 9 {
            return ["MultitaskingViewFrame", "XamlExplorerHostIslandWindow"].contains(&class_of(h.0 as isize).as_str());
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const HD: Area = [0, 0, 1920, 1080];

    #[test]
    fn shows_only_the_game() {
        let (mut e, start) = (Eye::default(), Instant::now());
        let mut go = |ms: u64, place: Option<Area>, above: &[(isize, Area)]| e.judge(1, place, above, HD, start + Duration::from_millis(ms));
        let view = |crop, covers: &[Area]| Ok(View { crop, covers: covers.to_vec() });
        // The window must stand still first.
        assert_eq!([go(0, Some(HD), &[]), go(299, Some(HD), &[])], [Err(Hidden::Moves), Err(Hidden::Moves)]);
        assert_eq!(go(300, Some(HD), &[]), view(HD, &[]));
        // A message of Windows: its place is black at once, and for a moment longer.
        let note = [1500, 900, 1900, 1060];
        assert_eq!(go(400, Some(HD), &[(7, note)]), view(HD, &[note]));
        assert_eq!(go(600, Some(HD), &[]), view(HD, &[note]));
        assert_eq!(go(700, Some(HD), &[]), view(HD, &[]));
        // A window that moves: also its old place is black.
        assert_eq!(go(800, Some(HD), &[(7, [0, 0, 300, 300])]), view(HD, &[[0, 0, 300, 300]]));
        assert_eq!(go(816, Some(HD), &[(7, [50, 0, 350, 300])]), view(HD, &[[0, 0, 350, 300]]));
        assert_eq!(go(1116, Some(HD), &[(7, [50, 0, 350, 300])]), view(HD, &[[50, 0, 350, 300]]));
        // A large window hides the game, also in the moment after it closed.
        assert_eq!(go(1200, Some(HD), &[(9, [-8, -8, 1928, 1088])]), Err(Hidden::Covered(9)));
        assert_eq!(go(1499, Some(HD), &[]), Err(Hidden::Covered(9)));
        assert_eq!(go(1500, Some(HD), &[]), view(HD, &[]));
        // Minimized and back.
        assert_eq!(go(1600, None, &[]), Err(Hidden::Away));
        assert_eq!([go(1700, Some(HD), &[]), go(2000, Some(HD), &[])], [Err(Hidden::Moves), view(HD, &[])]);
        // A game in a window: only its part of the screen. A window next to it does not matter.
        let small = [100, 100, 1380, 820];
        assert_eq!([go(2100, Some(small), &[]), go(2400, Some(small), &[(5, [1400, 0, 1900, 900])])], [Err(Hidden::Moves), view(small, &[])]);
        // Two thirds out of the screen, and a very small start window.
        let out = [1800, 100, 3000, 900];
        assert_eq!([go(2500, Some(out), &[]), go(3000, Some(out), &[])], [Err(Hidden::Away), Err(Hidden::Away)]);
        assert_eq!(go(3500, Some([0, 0, 220, 160]), &[]), Err(Hidden::Away));
    }

    /// The places count from the corner of the recorded screen. Another game starts the wait again.
    #[test]
    fn a_screen_at_the_left_side() {
        let (mut e, t) = (Eye::default(), Instant::now());
        let screen = [-1920, 0, 0, 1080];
        let mut go = |ms, game| e.judge(game, Some([-1920, 0, 0, 1080]), &[(3, [-100, 1000, 200, 1200])], screen, t + Duration::from_millis(ms));
        assert!(go(0, 1).is_err());
        assert_eq!(go(300, 1), Ok(View { crop: HD, covers: vec![[1820, 1000, 1920, 1080]] }));
        assert_eq!(go(400, 2), Err(Hidden::Moves));
    }

    /// The real windows of this PC, only to read. The desktop lies below all of them.
    #[test]
    fn real_windows() {
        unsafe {
            let desk = FindWindowW(windows::core::w!("Progman"), None).unwrap();
            let mut v = vec![];
            let screen = crate::screens::list().first().map_or(HD, |s| [s.at.0, s.at.1, s.at.0 + s.at.2, s.at.1 + s.at.3]);
            assert!((0..3).any(|_| windows_over(desk, screen, &mut v)));
            for w in &v {
                println!("{} {:?}", class_of(w.0), w.1);
            }
            let t = Instant::now();
            for _ in 0..1000 {
                windows_over(desk, screen, &mut v);
            }
            println!("one look: {:.1} us", t.elapsed().as_secs_f64() * 1e3);
            assert!(place_of(HWND::default()).is_none());
        }
    }
}
