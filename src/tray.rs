//! The menu of the tray icon, in the look of the window. It is its own process
//! (`openclip.exe --tray`) and ends when it closes. It sends the choice to the tray program.

use crate::app::{self, autostart_is_on, set_autostart, WINDOW_CLASS, WM_APP_COMMAND, WM_APP_STATUS};
use crate::gfx::*;
use crate::icons;
use crate::motion::Motion;
use crate::settings::Settings;
use crate::toast::present;
use crate::num::F;
use std::time::Instant;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("openclip_tray");
/// Room for the shadow.
pub const PAD: f32 = 24.0;
pub const W: f32 = 256.0;
const HEAD: f32 = 62.0;
const LINE: f32 = 34.0;
/// A thin line between two groups.
const GAP: f32 = 11.0;
const LINES: usize = 7;
pub const H: f32 = HEAD + LINES as f32 * LINE + 2.0 * GAP + 6.0;

/// Size of the logo at the top.
const LOGO: f32 = 28.0;

pub struct Tray {
    /// 0 = the tray program does not answer, 2 = recording, 4 = paused
    pub state: isize,
    /// How long the recording is, in ms and one more. 0 = there is none.
    pub film: u32,
    pub autostart: bool,
    pub s: Settings,
    /// The line under the mouse or from the arrow keys.
    pub at: Option<usize>,
    pub mo: Motion,
    /// The logo from the program file, and its size in pixels.
    pub logo: Option<(Vec<u8>, usize)>,
}

/// Icon, text, key, command.
type Entry = (&'static str, &'static str, String, usize);

/// The logo with its shading, in the pixels of the screen.
pub unsafe fn logo(g: &Gfx, scale: f32) -> Option<(Vec<u8>, usize)> {
    let icon = app::load_icon(app::Mark::App, (LOGO * scale).round() as i32);
    let px = g.icon_pixels(icon).ok();
    let _ = DestroyIcon(icon);
    px
}

impl Tray {
    fn list(&self) -> [Entry; LINES] {
        let paused = self.state == app::PAUSED;
        [
            (icons::MOVIE, "Save clip", self.s.hotkey_name(), app::CMD_SAVE),
            (
                if self.film > 0 { icons::PLAYER_STOP } else { icons::PLAYER_RECORD },
                if self.film > 0 { "Stop recording" } else { "Start recording" },
                self.s.record().map_or("R".into(), |k| k.name()),
                app::CMD_RECORD,
            ),
            (if paused { icons::PLAYER_PLAY } else { icons::PLAYER_PAUSE }, if paused { "Resume replay" } else { "Pause replay" }, "P".into(), app::CMD_PAUSE),
            (icons::EXTERNAL_LINK, "Open OpenClip", "O".into(), app::CMD_SETTINGS),
            (icons::FOLDER, "Clips folder", "F".into(), app::CMD_FOLDER),
            (icons::POWER, "Start with Windows", "W".into(), app::CMD_AUTOSTART),
            (icons::X, "Quit", "Q".into(), app::CMD_QUIT),
        ]
    }

    /// The place of a line.
    fn place(i: usize) -> R {
        let gaps = (i >= 3) as u32 + (i >= 5) as u32;
        r(PAD + 6.0, PAD + HEAD + i as f32 * LINE + gaps as f32 * GAP, W - 12.0, LINE)
    }

    pub unsafe fn draw(&mut self, c: &Canvas) {
        self.mo.frame();
        let k = self.mo.to("open", 0.0, 1.0, 30.0);
        let b = r(PAD, PAD, W, H);
        c.group(k, 8.0 * (1.0 - k), 0.96 + 0.04 * k, b, || {
            c.shadow(b, 12.0, 18.0, 0.6);
            c.fill(b, 12.0, C(0x161616, 1.0));
            c.ring(b.grow(-0.5), 11.5, wa(0.17), 1.0);

            // What the recorder does, with the logo.
            let on = self.state == 2;
            let (title, sub) = match self.state {
                2 if self.film > 0 => ("Recording", crate::ui::clock((self.film / 1000) as f64)),
                2 => ("Replay is on", self.s.keys_text()),
                app::PAUSED => ("Paused", "Nothing is recorded".to_string()),
                app::WAITS => ("Waiting for a game", "Nothing is recorded".to_string()),
                3 => ("No picture", "It starts again by itself".to_string()),
                _ => ("Starting", String::new()),
            };
            if let Some((px, n)) = &self.logo {
                let q = r(b.x + 13.0, b.y + 16.0, LOGO, LOGO);
                c.group(if on { 1.0 } else { 0.6 }, 0.0, 1.0, q, || c.pixels(px, *n, *n, q));
            }
            let up = if sub.is_empty() { 18.0 } else { 9.0 };
            c.text(title, r(b.x + 50.0, b.y + up, W - 62.0, 22.0), 13.5, true, Al::L, TEXT);
            c.text(&sub, r(b.x + 50.0, b.y + 29.0, W - 62.0, 18.0), 12.0, false, Al::L, SUB);

            for (i, (icon, text, key, cmd)) in self.list().into_iter().enumerate() {
                let q = Tray::place(i);
                if matches!(i, 0 | 3 | 5) {
                    c.fill(r(b.x + 1.0, q.y - if i == 0 { 5.0 } else { GAP / 2.0 + 0.5 }, b.w - 2.0, 1.0), 0.0, wa(0.08));
                }
                // A paused recorder has nothing to save.
                let off = cmd == app::CMD_SAVE && self.state != 2;
                let l = self.mo.on(("line", i), self.at == Some(i) && !off, 26.0);
                c.fill(q, 7.0, wa(0.10 * l));
                let col = if off { DIM } else { WHITE };
                let w = c.icon_text(icon, r(q.x + 12.0, q.y, 0.0, q.h), 13.0, false, col);
                c.text(text, r(q.x + 12.0 + w + 11.0, q.y - 0.5, q.w - 90.0, q.h), 13.0, false, Al::L, col);
                c.text(&key, r(q.right() - 70.0, q.y - 0.5, 60.0, q.h), 12.0, false, Al::R, SUB);
                if cmd == app::CMD_AUTOSTART {
                    let s = self.mo.on("auto", self.autostart, 34.0);
                    let m = r(q.right() - 46.0, q.y, 16.0, q.h);
                    c.group(s, 0.0, 0.6 + 0.4 * s, m, || {
                        c.icon_text(icons::CHECK, m, 13.0, true, WHITE);
                    });
                }
            }
        });
    }
}

struct Win {
    hwnd: HWND,
    g: Gfx,
    t: Tray,
    scale: f32,
    pos: POINT,
}

static mut WIN: *mut Win = std::ptr::null_mut();

impl Win {
    unsafe fn paint(&mut self) {
        let t = &mut self.t;
        let _ = present(self.hwnd, &self.g, self.scale, W + 2.0 * PAD, H + 2.0 * PAD, self.pos, 1.0, |c| t.draw(c));
    }

    fn line(&self, lp: LPARAM) -> Option<usize> {
        let (x, y) = ((lp.0 & 0xffff) as i16 as f32 / self.scale, (lp.0 >> 16 & 0xffff) as i16 as f32 / self.scale);
        (0..LINES).find(|i| Tray::place(*i).has(x, y))
    }

    unsafe fn run(&mut self, i: usize) {
        let cmd = self.t.list()[i].3;
        match cmd {
            app::CMD_SAVE if self.t.state != 2 => return,
            // The check mark changes, and the menu stays.
            app::CMD_AUTOSTART => {
                set_autostart(!self.t.autostart);
                self.t.autostart = autostart_is_on();
                return self.paint();
            }
            app::CMD_SETTINGS => crate::ui::open_window(&["--ui".to_string()]),
            _ => {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                if let Ok(h) = FindWindowW(WINDOW_CLASS, w!("OpenClip")) {
                    let _ = PostMessageW(h, WM_APP_COMMAND, WPARAM(cmd), LPARAM(0));
                }
            }
        }
        let _ = DestroyWindow(self.hwnd);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if WIN.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let w = &mut *WIN;
    match msg {
        WM_MOUSEMOVE => {
            let new = w.line(lp);
            if new != w.t.at {
                w.t.at = new;
                w.paint();
            }
        }
        WM_LBUTTONUP => {
            if let Some(i) = w.line(lp) {
                w.run(i);
            }
        }
        WM_KEYDOWN => {
            let k = VIRTUAL_KEY(wp.0 as u16);
            let n = w.t.at;
            match k {
                VK_ESCAPE => drop(DestroyWindow(hwnd)),
                VK_DOWN => w.t.at = Some(n.map_or(0, |i| (i + 1) % LINES)),
                VK_UP => w.t.at = Some(n.map_or(LINES - 1, |i| (i + LINES - 1) % LINES)),
                VK_RETURN | VK_SPACE => {
                    if let Some(i) = n {
                        w.run(i);
                        return LRESULT(0);
                    }
                }
                _ => {
                    let key = (wp.0 as u8 as char).to_string();
                    let i = if k == VK_S {
                        Some(0)
                    } else if k == VK_R {
                        Some(1)
                    } else { w.t.list().iter().position(|e| e.2 == key) };
                    if let Some(i) = i {
                        w.run(i);
                        return LRESULT(0);
                    }
                }
            }
            w.paint();
        }
        WM_ACTIVATE if wp.0 & 0xffff == 0 => drop(PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0))),
        // When Windows did not give the menu the keyboard, it still closes on a click outside.
        WM_TIMER => {
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            let pressed = GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 || GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0;
            let (x, y) = ((p.x - w.pos.x) as f32 / w.scale, (p.y - w.pos.y) as f32 / w.scale);
            if pressed && !r(PAD, PAD, W, H).has(x, y) {
                let _ = DestroyWindow(hwnd);
            }
        }
        WM_DESTROY => PostQuitMessage(0),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

pub fn run() {
    let start = Instant::now();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let Ok(g) = Gfx::new() else { return };
        let ask = |msg, what| FindWindowW(WINDOW_CLASS, w!("OpenClip")).map_or(0, |h| SendMessageW(h, msg, WPARAM(what), LPARAM(0)).0);
        let (state, film) = (ask(WM_APP_STATUS, 0), ask(app::WM_APP_INFO, 5) as u32);
        let instance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance, lpszClassName: CLASS, hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&class);
        let scale = GetDpiForSystem() as f32 / 96.0;
        // Next to the mouse, and always complete on the screen.
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let mut m = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST), &mut m);
        let a = m.rcWork;
        let (w, h, d) = ((W * scale) as i32, (H * scale) as i32, (8.0 * scale) as i32);
        let x = (p.x - w / 2).min(a.right - w - d).max(a.left + d);
        let y = if p.y > (a.top + a.bottom) / 2 { p.y.min(a.bottom) - h - d } else { p.y.max(a.top) + d }.min(a.bottom - h - d).max(a.top + d);
        let pad = (PAD * scale) as i32;
        let Ok(hwnd) = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW, CLASS, w!("OpenClip menu"), WS_POPUP, x - pad, y - pad, 10, 10, None, None, instance, None) else { return };
        let logo = logo(&g, scale);
        let t = Tray { logo, state, film, autostart: autostart_is_on(), s: Settings::load(), at: None, mo: Motion::new(!crate::ui::animations()) };
        WIN = Box::into_raw(Box::new(Win { hwnd, g, t, scale, pos: POINT { x: x - pad, y: y - pad } }));
        // The first value of a movement is its end. So count one picture before the first one.
        (*WIN).t.mo.frame();
        (*WIN).paint();
        if std::env::args().any(|a| a == "--time") {
            // Measurement: the time to the first picture. The menu does not appear.
            println!("tray menu ready after {:.0} ms (process start {:.0} ms before)", F(start.elapsed().as_secs_f64() * 1000.0), F(crate::START.get().map_or(0.0, |s| (start - *s).as_secs_f64() * 1000.0)));
            return;
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        SetTimer(hwnd, 1, 80, None);
        let mut msg = MSG::default();
        loop {
            if (*WIN).t.mo.busy {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        return;
                    }
                    DispatchMessageW(&msg);
                }
                (*WIN).paint();
                crate::ui::next_frame();
            } else {
                if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    return;
                }
                DispatchMessageW(&msg);
            }
        }
    }
}
