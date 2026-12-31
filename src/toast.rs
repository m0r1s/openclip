//! The popup in the screen corner: "Clip saved" and other short messages.
//! It is its own process (`openclip.exe --toast <kind> [clip]`) and ends after some seconds.
//! It only shows information. Mouse clicks go through it to the game, it never takes the focus,
//! and Windows leaves it out of screen captures.

use crate::app::wide;
use crate::gfx::*;
use crate::num::Within;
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
pub const H: f32 = 72.0;
/// The picture of a clip goes to the edges of the box.
const PIC: f32 = 125.0;
/// The line at the lower edge gets shorter until the popup goes.
const LINE_H: f32 = 3.0;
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
    /// `left`: how much of the time is left, 0 to 1. None = no line.
    pub unsafe fn draw(&self, c: &Canvas, left: Option<f32>) {
        let b = r(PAD, PAD, W, H);
        // Red: something did not work.
        let bad = matches!(self.kind, Kind::Failed | Kind::Hotkey | Kind::Stopped | Kind::FilmFull | Kind::FilmFailed | Kind::FilmKept);
        let (title, sub, icon) = match self.kind {
            Kind::Saved => ("Clip saved".to_string(), self.len.map_or(String::new(), crate::ui::clock), icons::CHECK),
            Kind::Failed => ("Clip not saved".to_string(), "Check the save folder".to_string(), icons::ALERT_TRIANGLE),
            Kind::NoGame => ("No game to clip".to_string(), "\"Only the game\" is on".to_string(), icons::DEVICE_GAMEPAD_2),
            Kind::Waits => ("Waiting for a game".to_string(), "The replay starts with it".to_string(), icons::DEVICE_GAMEPAD_2),
            Kind::Hotkey => (format!("{} is in use", self.hotkey), "Choose another hotkey".to_string(), icons::KEYBOARD),
            Kind::Ready => ("Replay is on".to_string(), self.keys.clone(), icons::HISTORY),
            Kind::Stopped => ("Replay stopped".to_string(), "It starts again by itself".to_string(), icons::ALERT_TRIANGLE),
            Kind::Again => ("Replay is on again".to_string(), "The buffer starts from zero".to_string(), icons::HISTORY),
            Kind::Update => ("Update available".to_string(), format!("Open OpenClip to get {}", self.hotkey), icons::DOWNLOAD),
            Kind::Filming => ("Recording started".to_string(), self.record.as_ref().map_or("Stop it in OpenClip".to_string(), |k| format!("{k} stops it")), icons::VIDEO),
            Kind::Filmed => ("Recording saved".to_string(), self.len.map_or(String::new(), crate::ui::clock), icons::CHECK),
            Kind::FilmFull => ("Recording stopped".to_string(), "It is saved. The disk is full".to_string(), icons::ALERT_TRIANGLE),
            Kind::FilmKept => ("Recording not ready yet".to_string(), "It is safe. OpenClip tries again".to_string(), icons::ALERT_TRIANGLE),
            Kind::FilmFailed => ("Recording not possible".to_string(), "Check the save folder".to_string(), icons::ALERT_TRIANGLE),
        };
        let colour = if bad { RED } else { WHITE };
        let line = if left.is_some() { LINE_H } else { 0.0 };
        c.shadow(b, BIG, 18.0, 0.55);
        c.fill(b, BIG, POPUP);
        c.clip(b, BIG);
        let x = if let (Kind::Saved | Kind::Filmed, Some(img)) = (self.kind, &self.img) {
            c.image("thumb", img, r(b.x, b.y, PIC, H), 0.0);
            PIC + 14.0
        } else {
            c.icon_big(icon, r(b.x + 16.0, b.y, 38.0, H - line), 36.0, colour);
            68.0
        };
        if let Some(left) = left {
            let y = b.bottom() - LINE_H;
            c.fill(r(b.x, y, W, LINE_H), 0.0, C(0x3a3a3a, 1.0));
            c.fill(r(b.x, y, W * left, LINE_H), 0.0, if bad { RED } else { TEXT });
        }
        c.unclip();
        c.edge(b, BIG, wa(0.20), wa(0.11));
        let (y, w) = (b.y + (H - line) / 2.0, W - x - 8.0);
        c.text(&title, r(b.x + x, y - 20.0, w, 22.0), 14.0, true, Al::L, TEXT);
        c.text(&sub, r(b.x + x, y, w, 20.0), 12.0, false, Al::L, SUB);
    }
}

struct Win {
    hwnd: HWND,
    g: Gfx,
    t: Toast,
    scale: f32,
    pic: Option<Layer>,
    /// The pixels of the line: complete, and when the time is over.
    line: [Vec<u32>; 2],
    start: Instant,
    x: i32,
    y: i32,
    closing: Option<Instant>,
    still: bool,
    /// At the left side of the screen, so it comes from there.
    left: bool,
}

/// The timer of the line. 30 pictures per second.
const LINE: usize = 2;

static mut WIN: *mut Win = std::ptr::null_mut();

impl Win {
    /// The popup glides in from the edge, and goes out the same way.
    /// Returns its place, its opacity and true while it moves.
    fn motion(&self) -> (POINT, u8, bool) {
        let (t, out) = (self.start.elapsed().as_secs_f32() / 0.45, self.closing.map(|c| c.elapsed().as_secs_f32() / 0.26));
        let shown = match out {
            Some(t) => 1.0 - t.min(1.0).powi(2),
            None => 1.0 - (1.0 - t.min(1.0)).powi(4),
        };
        let shown = if self.still { out.is_none() as u32 as f32 } else { shown };
        let side = if self.left { -40.0 } else { 40.0 };
        let pos = POINT { x: self.x + ((1.0 - shown) * side * self.scale) as i32, y: self.y };
        (pos, (shown * 255.0) as u8, (t < 1.0 && !self.still) || out.is_some())
    }

    /// The place, the opacity and the end of the line change. The rest of the picture stays, so this costs little next
    /// to a game.
    unsafe fn step(&mut self) {
        let (pos, alpha, moving) = self.motion();
        let Some(pic) = &self.pic else { return };
        let part = if self.still || self.closing.is_some() { None } else { Some(self.shorten(pic, 1.0 - self.start.elapsed().as_secs_f32() / SHOW_S)) };
        if moving || part.is_some() {
            pic.show(self.hwnd, pos, alpha, part.as_ref().filter(|_| !moving));
        }
    }

    /// Where the line is, in pixels.
    fn strip(&self) -> RECT {
        let k = self.scale;
        // Its upper edge can be in the middle of a pixel.
        RECT { left: (PAD * k) as i32, top: ((PAD + H - LINE_H) * k) as i32, right: ((PAD + W) * k).ceil() as i32, bottom: ((PAD + H) * k).ceil() as i32 }
    }

    /// Put the line together from its two pictures. One pixel at its end is a mix of both, so the end moves softly.
    unsafe fn shorten(&self, pic: &Layer, left: f32) -> RECT {
        let part = self.strip();
        let end = (PAD + W * left.within(0.0, 1.0)) * self.scale;
        for (i, p) in pic.rows(&part).iter_mut().enumerate() {
            let k = (end - (i as i32 % pic.size.cx) as f32).within(0.0, 1.0);
            let (full, gone) = (self.line[0][i], self.line[1][i]);
            let mix = |n: u32| ((full >> n & 255) as f32 * k + (gone >> n & 255) as f32 * (1.0 - k)).round() as u32;
            *p = mix(24) << 24 | mix(16) << 16 | mix(8) << 8 | mix(0);
        }
        part
    }

    unsafe fn paint(&mut self) -> windows::core::Result<()> {
        let draw = |left| Layer::new(&self.g, self.scale, W + 2.0 * PAD, H + 2.0 * PAD, |c| self.t.draw(c, left));
        let pic = if self.still {
            draw(None)?
        } else {
            let (gone, pic, part) = (draw(Some(0.0))?, draw(Some(1.0))?, self.strip());
            self.line = [pic.rows(&part).to_vec(), gone.rows(&part).to_vec()];
            pic
        };
        let (pos, alpha, _) = self.motion();
        pic.show(self.hwnd, pos, alpha, None);
        self.pic = Some(pic);
        Ok(())
    }
}

/// The picture of a window that is see-through where nothing is drawn.
pub struct Layer {
    dc: HDC,
    dib: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    size: SIZE,
}

impl Layer {
    pub unsafe fn new(g: &Gfx, scale: f32, w: f32, h: f32, draw: impl FnOnce(&Canvas)) -> windows::core::Result<Layer> {
        let (pw, ph) = ((w * scale) as i32, (h * scale) as i32);
        let (bmp, s) = g.offscreen(pw as u32, ph as u32, scale)?;
        let c = s.canvas(g);
        s.rt.BeginDraw();
        c.clear(C(0, 0.0));
        draw(&c);
        s.rt.EndDraw(None, None)?;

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
        let dc = CreateCompatibleDC(None);
        let mut bits = std::ptr::null_mut();
        let dib = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0).inspect_err(|_| _ = DeleteDC(dc))?;
        let layer = Layer { dc, dib, old: SelectObject(dc, dib), bits: bits as *mut u32, size: SIZE { cx: pw, cy: ph } };
        bmp.CopyPixels(std::ptr::null(), pw as u32 * 4, std::slice::from_raw_parts_mut(bits as *mut u8, (pw * ph * 4) as usize))?;
        Ok(layer)
    }

    /// `part`: only this part of the picture is new.
    pub unsafe fn show(&self, hwnd: HWND, pos: POINT, alpha: u8, part: Option<&RECT>) {
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 };
        let from = POINT::default();
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            pptDst: &pos,
            psize: &self.size,
            hdcSrc: self.dc,
            pptSrc: &from,
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: part.map_or(std::ptr::null(), |p| p),
            ..Default::default()
        };
        let _ = UpdateLayeredWindowIndirect(hwnd, &info);
    }

    /// The pixels of this part.
    unsafe fn rows(&self, part: &RECT) -> &mut [u32] {
        let w = self.size.cx;
        std::slice::from_raw_parts_mut(self.bits.add((part.top * w) as usize), ((part.bottom - part.top) * w) as usize)
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.dib);
            let _ = DeleteDC(self.dc);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if WIN.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let t = &mut *WIN;
    match msg {
        WM_TIMER if wp.0 == LINE => t.step(),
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
        let (img, len) = path.as_ref().filter(|_| good).map_or((None, None), |p| media::thumb(p, 256));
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
        WIN = Box::into_raw(Box::new(Win { hwnd, g, t, scale, pic: None, line: Default::default(), start: Instant::now(), x, y, closing: None, still: !crate::ui::animations(), left: s.corner % 2 == 1 }));
        let _ = (*WIN).paint();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(hwnd, 1, (SHOW_S * 1000.0) as u32, None);
        if !(*WIN).still {
            SetTimer(hwnd, LINE, 33, None);
        }
        let mut msg = MSG::default();
        loop {
            let moving = (*WIN).motion().2;
            if moving {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                (*WIN).step();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn popup(kind: Kind, img: Option<Img>) -> Toast {
        Toast { kind, img, len: Some(30.0), hotkey: if kind == Kind::Update { "1.2.0" } else { "F8" }.into(), keys: "F8 30 s, F9 2 min".into(), record: Some("Ctrl+F8".into()) }
    }

    unsafe fn window(hwnd: HWND, kind: Kind, img: Option<Img>, scale: f32) -> Win {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        Win { hwnd, g: Gfx::new().unwrap(), t: popup(kind, img), scale, pic: None, line: Default::default(), start: Instant::now(), x: 40, y: 40, closing: None, still: false, left: true }
    }

    /// The line that is put together is the same as a drawn one, and nothing else changes.
    #[test]
    fn line_gets_shorter() {
        unsafe {
            for (kind, scale) in [(Kind::Ready, 1.0), (Kind::Stopped, 1.25), (Kind::Saved, 1.5), (Kind::Filming, 2.0)] {
                let mut win = window(HWND::default(), kind, Some(Img { w: 2, h: 1, px: vec![200; 8] }), scale);
                win.paint().unwrap();
                let pic = win.pic.take().unwrap();
                let all = |l: &Layer| std::slice::from_raw_parts(l.bits, (l.size.cx * l.size.cy) as usize).to_vec();
                for left in [1.0, 0.75, 0.5, 0.0, -0.1] {
                    win.shorten(&pic, left);
                    let drawn = Layer::new(&win.g, scale, W + 2.0 * PAD, H + 2.0 * PAD, |c| win.t.draw(c, Some(left.max(0.0)))).unwrap();
                    for (i, (a, b)) in all(&pic).iter().zip(&all(&drawn)).enumerate() {
                        let far = (0..4).map(|n| ((a >> (8 * n) & 255) as i32 - (b >> (8 * n) & 255) as i32).abs()).max().unwrap();
                        assert!(far <= 2, "{scale} {left}: {} {}: {a:x} {b:x}", i as i32 % pic.size.cx, i as i32 / pic.size.cx);
                    }
                }
            }
        }
    }

    /// A window on the screen for a moment: Windows shows the new end of the line, also when it gets only that part.
    #[test]
    #[ignore]
    fn windows_shows_the_line() {
        unsafe {
            let how = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            let hwnd = CreateWindowExW(how, w!("STATIC"), None, WS_POPUP, 0, 0, 10, 10, None, None, None, None).unwrap();
            let mut win = window(hwnd, Kind::Ready, None, 1.0);
            win.paint().unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let screen = GetDC(None);
            for at in [1.0f32, 2.0, 3.0] {
                win.start = Instant::now() - std::time::Duration::from_secs_f32(at);
                win.step();
                std::thread::sleep(std::time::Duration::from_millis(80));
                let y = 40 + (PAD + H - LINE_H) as i32;
                // From here on the round corner is over.
                let n = 20 + (20..W as i32).filter(|x| GetPixel(screen, 40 + PAD as i32 + x, y).0 == TEXT.0).count() as i32;
                assert!((n as f32 - W * (1.0 - at / SHOW_S)).abs() <= 3.0, "after {at} s: {n} of {W}");
            }
            ReleaseDC(None, screen);
            let _ = DestroyWindow(hwnd);
        }
    }

    /// All popups on a picture of a game: `bg.raw` (1200 x 672) and `t.raw` (480 x 270) in OPENCLIP_TEST_OUT, BGRA.
    #[test]
    #[ignore]
    fn on_a_game() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let dir = PathBuf::from(std::env::var("OPENCLIP_TEST_OUT").unwrap());
            let raw = |n: &str, w: u32, h: u32| Img { w, h, px: std::fs::read(dir.join(n)).unwrap() };
            let g = Gfx::new().unwrap();
            let (w, h, k) = (900.0, 480.0, 2.0);
            let (bmp, s) = g.offscreen((w * k) as u32, (h * k) as u32, k).unwrap();
            let c = s.canvas(&g);
            s.rt.BeginDraw();
            c.image("bg", &raw("bg.raw", 1200, 672), r(0.0, 0.0, w, h), 0.0);
            let kinds = [Kind::Saved, Kind::Ready, Kind::Filming, Kind::Filmed, Kind::Again, Kind::Waits, Kind::NoGame, Kind::Update, Kind::Stopped, Kind::Failed, Kind::Hotkey, Kind::FilmFull, Kind::FilmKept, Kind::FilmFailed, Kind::Saved];
            for (i, kind) in kinds.into_iter().enumerate() {
                // The last one: Windows has no picture of the clip.
                let t = popup(kind, (i < 14).then(|| raw("t.raw", 480, 270)));
                c.set_origin((i % 3) as f32 * 294.0, (i / 3) as f32 * 90.0 - 6.0);
                t.draw(&c, Some(0.62));
            }
            s.rt.EndDraw(None, None).unwrap();
            g.save_png(&bmp, &dir.join("final.png")).unwrap();
        }
    }
}
