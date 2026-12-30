//! The popup in the screen corner: "Clip saved" and other short messages.
//! It is its own process (`openclip.exe --toast <kind> [clip]`) and ends after some seconds.
//! It only shows information. Mouse clicks go through it to the game, it never takes the focus,
//! and Windows leaves it out of screen captures.

use crate::app::wide;
use crate::gfx::*;
use crate::settings::Settings;
use crate::{icons, media};
use std::path::PathBuf;
use std::time::Instant;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;

/// The recorder gives the name of its screen to the popup in this variable.
pub const SCREEN: &str = "OPENCLIP_SCREEN";
const CLASS: PCWSTR = w!("openclip_toast");
/// Room for the shadow around the popup.
pub const PAD: f32 = 24.0;
pub const W: f32 = 264.0;
pub const H: f32 = 76.0;
const SHOW_S: f32 = 4.0;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Saved,
    Failed,
    /// Only the game is recorded, and there was no game.
    NoGame,
    /// The replay is off until a game runs.
    Waits,
    Hotkey,
    Ready,
    /// The recorder does not work.
    Stopped,
    /// It works again.
    Again,
    /// There is a new version.
    Update,
    /// A recording from start to stop: it begins, it is saved, the disk is full, it is not saved.
    Filming,
    Filmed,
    FilmFull,
    FilmFailed,
    FilmKept,
}

pub struct Toast {
    pub kind: Kind,
    pub img: Option<Img>,
    pub len: Option<f64>,
    /// The key that another program has, or the new version.
    pub hotkey: String,
    /// What the keys do.
    pub keys: String,
    /// The key that stops a recording.
    pub record: Option<String>,
}

impl Toast {
    pub unsafe fn draw(&self, c: &Canvas) {
        let b = r(PAD, PAD, W, H);
        c.shadow(b, 12.0, 18.0, 0.55);
        c.fill_v(b, 12.0, C(0x1d1d1d, 1.0), C(0x121212, 1.0));
        // Red: something did not work.
        let bad = matches!(self.kind, Kind::Failed | Kind::Hotkey | Kind::Stopped | Kind::FilmFull | Kind::FilmFailed | Kind::FilmKept);
        if bad {
            c.edge(b, 12.0, C(RED.0, 0.75), C(RED.0, 0.3));
        } else {
            c.edge(b, 12.0, wa(0.24), wa(0.09));
        }
        let (title, sub, icon) = match self.kind {
            Kind::Saved => ("Clip saved".to_string(), self.len.map_or(String::new(), crate::ui::clock), icons::CHECK),
            Kind::Failed => ("Clip not saved".to_string(), "Check the save folder".to_string(), icons::ALERT_TRIANGLE),
            Kind::NoGame => ("No game to clip".to_string(), "\"Only the game\" is on".to_string(), icons::DEVICE_GAMEPAD_2),
            Kind::Waits => ("Waiting for a game".to_string(), "The replay starts with it".to_string(), icons::DEVICE_GAMEPAD_2),
            Kind::Hotkey => (format!("{} is in use", self.hotkey), "Choose another hotkey".to_string(), icons::KEYBOARD),
            Kind::Ready => ("Replay is on".to_string(), self.keys.clone(), icons::PLAYER_RECORD),
            Kind::Stopped => ("Replay stopped".to_string(), "It starts again by itself".to_string(), icons::ALERT_TRIANGLE),
            Kind::Again => ("Replay is on again".to_string(), "The buffer starts from zero".to_string(), icons::PLAYER_RECORD),
            Kind::Update => ("Update available".to_string(), format!("Open OpenClip to get {}", self.hotkey), icons::DOWNLOAD),
            Kind::Filming => ("Recording started".to_string(), self.record.as_ref().map_or("Stop it in OpenClip".to_string(), |k| format!("{k} stops it")), icons::PLAYER_RECORD),
            Kind::Filmed => ("Recording saved".to_string(), self.len.map_or(String::new(), crate::ui::clock), icons::CHECK),
            Kind::FilmFull => ("Recording stopped".to_string(), "It is saved. The disk is full".to_string(), icons::ALERT_TRIANGLE),
            Kind::FilmKept => ("Recording not ready yet".to_string(), "It is safe. OpenClip tries again".to_string(), icons::ALERT_TRIANGLE),
            Kind::FilmFailed => ("Recording not possible".to_string(), "Check the save folder".to_string(), icons::ALERT_TRIANGLE),
        };
        let mut x = PAD + 10.0;
        if let (Kind::Saved | Kind::Filmed, Some(img)) = (self.kind, &self.img) {
            let t = r(x, PAD + 10.0, 100.0, 56.0);
            c.image("thumb", img, t, 6.0);
            c.edge(t, 6.0, wa(0.22), wa(0.10));
            x += 112.0;
        } else {
            let t = r(x, PAD + 14.0, 48.0, 48.0);
            if bad {
                c.fill(t, 10.0, C(0x351413, 1.0));
                c.ring(t.grow(-0.5), 9.5, C(RED.0, 0.4), 1.0);
            } else {
                c.sunk(t, 10.0);
            }
            c.icon(icon, t, 22.0, if bad { RED } else { WHITE });
            x += 62.0;
        }
        let right = PAD + W - 12.0;
        c.text(&title, r(x, PAD + 17.0, right - x, 22.0), 14.0, true, Al::L, TEXT);
        c.text(&sub, r(x, PAD + 38.0, right - x, 20.0), 12.0, false, Al::L, SUB);
    }
}

struct Win {
    hwnd: HWND,
    g: Gfx,
    t: Toast,
    scale: f32,
    start: Instant,
    x: i32,
    y: i32,
    closing: Option<Instant>,
    still: bool,
    /// At the left side of the screen, so it comes from there.
    left: bool,
}

static mut WIN: *mut Win = std::ptr::null_mut();

impl Win {
    /// The popup glides in from the edge, and goes out the same way.
    /// Returns its place, its opacity and true while it moves.
    fn motion(&self) -> (POINT, BLENDFUNCTION, bool) {
        let (t, out) = (self.start.elapsed().as_secs_f32() / 0.45, self.closing.map(|c| c.elapsed().as_secs_f32() / 0.26));
        let shown = match out {
            Some(t) => 1.0 - t.min(1.0).powi(2),
            None => 1.0 - (1.0 - t.min(1.0)).powi(4),
        };
        let shown = if self.still { out.is_none() as u32 as f32 } else { shown };
        let side = if self.left { -40.0 } else { 40.0 };
        let pos = POINT { x: self.x + ((1.0 - shown) * side * self.scale) as i32, y: self.y };
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: (shown * 255.0) as u8, AlphaFormat: AC_SRC_ALPHA as u8 };
        (pos, blend, t < 1.0 || out.is_some())
    }

    /// Only the place and the opacity change. Windows keeps the picture, so this costs little next to a game.
    unsafe fn glide(&self) {
        let (pos, blend, _) = self.motion();
        let _ = UpdateLayeredWindow(self.hwnd, None, Some(&pos), None, None, None, COLORREF(0), Some(&blend), ULW_ALPHA);
    }

    unsafe fn paint(&mut self) -> windows::core::Result<()> {
        let (pos, blend, _) = self.motion();
        present(self.hwnd, &self.g, self.scale, W + 2.0 * PAD, H + 2.0 * PAD, pos, blend.SourceConstantAlpha as f32 / 255.0, |c| self.t.draw(c))
    }
}

/// Draw a window that is see-through where nothing is drawn.
pub unsafe fn present(hwnd: HWND, g: &Gfx, scale: f32, w: f32, h: f32, pos: POINT, alpha: f32, draw: impl FnOnce(&Canvas)) -> windows::core::Result<()> {
    let (pw, ph) = ((w * scale) as i32, (h * scale) as i32);
    let (bmp, s) = g.offscreen(pw as u32, ph as u32, scale)?;
    let c = s.canvas(g);
    s.rt.BeginDraw();
    c.clear(C(0, 0.0));
    draw(&c);
    s.rt.EndDraw(None, None)?;

    let screen = GetDC(None);
    let dc = CreateCompatibleDC(screen);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: pw,
            biHeight: -ph,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let dib = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
    let len = (pw * ph * 4) as usize;
    let copied = bmp.CopyPixels(std::ptr::null(), pw as u32 * 4, std::slice::from_raw_parts_mut(bits as *mut u8, len));
    let old = SelectObject(dc, dib);
    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: (alpha * 255.0) as u8, AlphaFormat: AC_SRC_ALPHA as u8 };
    let size = SIZE { cx: pw, cy: ph };
    let _ = UpdateLayeredWindow(hwnd, screen, Some(&pos), Some(&size), dc, Some(&POINT::default()), COLORREF(0), Some(&blend), ULW_ALPHA);
    SelectObject(dc, old);
    let _ = DeleteObject(dib);
    let _ = DeleteDC(dc);
    ReleaseDC(None, screen);
    copied
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if WIN.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let t = &mut *WIN;
    match msg {
        WM_TIMER => {
            // The time is over.
            let _ = KillTimer(hwnd, 1);
            t.closing.get_or_insert(Instant::now());
        }
        // A new popup comes. This one goes out softly.
        WM_CLOSE => {
            t.closing.get_or_insert(Instant::now());
        }
        WM_DESTROY => PostQuitMessage(0),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

/// The place of the popup window in the free area of a screen. `corner` is a number in `settings::CORNERS`.
fn place(area: RECT, corner: u32, scale: f32) -> (i32, i32) {
    let (far, near) = (|v: f32| ((v + PAD + 16.0) * scale) as i32, ((16.0 - PAD) * scale) as i32);
    let x = if corner % 2 == 1 { area.left + near } else { area.right - far(W) };
    let y = if corner >= 2 { area.bottom - far(H) } else { area.top + near };
    (x, y)
}

pub fn run(kind: &str, path: Option<PathBuf>) {
    // The user asked for a clip.
    let asked = kind == "waitsave";
    let kind = match kind {
        "saved" => Kind::Saved,
        "failed" => Kind::Failed,
        "nogame" => Kind::NoGame,
        "waits" | "waitsave" => Kind::Waits,
        "hotkey" => Kind::Hotkey,
        "stopped" => Kind::Stopped,
        "again" => Kind::Again,
        "update" => Kind::Update,
        "filming" => Kind::Filming,
        "filmed" => Kind::Filmed,
        "filmfull" => Kind::FilmFull,
        "filmfailed" => Kind::FilmFailed,
        "filmkept" => Kind::FilmKept,
        _ => Kind::Ready,
    };
    unsafe {
        let s = Settings::load();
        // The sound comes first: it must not wait for the picture.
        let good = matches!(kind, Kind::Saved | Kind::Filmed);
        // These popups come in any case.
        let always = matches!(kind, Kind::Hotkey | Kind::Stopped | Kind::Again | Kind::Update | Kind::FilmFull | Kind::FilmFailed | Kind::FilmKept);
        // The start of a recording has no sound: it would be in the recording.
        if s.sound && (good || asked || matches!(kind, Kind::Failed | Kind::NoGame | Kind::Stopped | Kind::FilmFull | Kind::FilmFailed | Kind::FilmKept)) {
            crate::sound::play(good, !s.popup && !always);
        }
        if !s.popup && !always {
            return;
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _ = windows::Win32::Media::MediaFoundation::MFStartup(
            windows::Win32::Media::MediaFoundation::MF_VERSION,
            windows::Win32::Media::MediaFoundation::MFSTARTUP_LITE,
        );
        let hotkey = path.as_ref().filter(|_| matches!(kind, Kind::Hotkey | Kind::Update)).map_or(s.hotkey_name(), |p| p.display().to_string());
        let (img, len) = path.as_ref().filter(|_| good).map_or((None, None), |p| media::thumb(p, 200));
        // A new popup replaces the old one.
        if let Ok(old) = FindWindowW(CLASS, None) {
            let _ = PostMessageW(old, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        let Ok(g) = Gfx::new() else { return };
        let instance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        // On the screen that OpenClip records.
        let (area, monitor) = crate::screens::work_area(&std::env::var(SCREEN).unwrap_or_default());
        let (mut dpi, mut dpi_y) = (GetDpiForSystem(), 0);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        let scale = dpi as f32 / 96.0;
        let (x, y) = place(area, s.corner, scale);
        let title = wide("OpenClip");
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
            PCWSTR(title.as_ptr()),
            WS_POPUP,
            x,
            y,
            10,
            10,
            None,
            None,
            instance,
            None,
        ) else {
            return;
        };
        // The popup must not be in the next clip. Older Windows versions do not know this. Then it is visible.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let t = Toast { kind, img, len, hotkey, keys: s.keys_text(), record: s.record().map(|k| k.name()) };
        WIN = Box::into_raw(Box::new(Win { hwnd, g, t, scale, start: Instant::now(), x, y, closing: None, still: !crate::ui::animations(), left: s.corner % 2 == 1 }));
        let _ = (*WIN).paint();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(hwnd, 1, (SHOW_S * 1000.0) as u32, None);
        let mut msg = MSG::default();
        loop {
            let moving = (*WIN).motion().2;
            if moving {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                (*WIN).glide();
                if (*WIN).closing.map_or(false, |c| c.elapsed().as_millis() > 270) {
                    let _ = DestroyWindow(hwnd);
                    return;
                }
                crate::ui::next_frame();
            } else {
                // Between the two movements the process sleeps.
                if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    return;
                }
                DispatchMessageW(&msg);
            }
        }
    }
}

#[cfg(test)]
mod place_tests {
    use super::*;

    /// In each corner the box is 16 px from the edges, also on a screen at the left side and with 150 %.
    #[test]
    fn corners() {
        for (area, k) in [(RECT { left: 0, top: 0, right: 1920, bottom: 1040 }, 1.0), (RECT { left: -2560, top: 200, right: 0, bottom: 1600 }, 1.5)] {
            for corner in 0..4 {
                let (x, y) = place(area, corner, k);
                let px = |v: f32| (v * k) as i32;
                let near = if corner % 2 == 1 { x + px(PAD) - area.left } else { area.right - (x + px(PAD + W)) };
                let edge = if corner >= 2 { area.bottom - (y + px(PAD + H)) } else { y + px(PAD) - area.top };
                assert!((near - px(16.0)).abs() <= 1 && (edge - px(16.0)).abs() <= 1, "corner {corner}: {near} {edge}");
            }
        }
    }
}
