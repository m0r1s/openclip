//! "Only the game": the picture of one window, without the windows over it.
//!
//! Windows.Graphics.Capture can record a window, but Windows 10 draws a yellow frame around it, and no program can turn
//! that off. So OpenClip does not record the game window. It makes a window of its own that nobody sees, Windows shows a
//! live thumbnail of the game in it, and OpenClip records that one. Nothing is loaded into the game.

use crate::only::Area;
use std::time::{Duration, Instant};
use windows::core::{factory, w, Interface, Result, PCWSTR};
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("openclip_mirror");

unsafe extern "system" fn on_message(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m != WM_CLOSE {
        return DefWindowProcW(h, m, w, l);
    }
    // Only `Drop` closes this window. For Windows it is the visible one of the program, so "End task" and `taskkill` ask
    // this window to close and not the main one.
    if let Ok(main) = FindWindowW(crate::app::WINDOW_CLASS, None) {
        let _ = PostMessageW(main, m, w, l);
    }
    LRESULT(0)
}

/// Our window. It closes itself, also when a later step of `Mirror::new` fails.
struct Pane(HWND);

impl Drop for Pane {
    fn drop(&mut self) {
        // This also ends the thumbnail.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// The recording of our window. A new start needs up to some seconds, so there are few of them: see `rest`. After each
/// start, the counter of Windows for the video memory of this program shows 8 MB more until the program ends, but the
/// memory in use on the card stays the same (measured over two hours).
///
/// The newest picture stays open until the next one is there. There are two in all, so Windows
/// makes only one new picture for each one that we take, and not 240 per second.
struct Tape {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame: Option<Direct3D11CaptureFrame>,
}

impl Drop for Tape {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub struct Mirror {
    /// 0 = none yet.
    pub game: isize,
    pub size: (i32, i32),
    /// The size of the pictures. The game is in the left upper corner. Windows does not free the old pictures after a
    /// change of this size, so it changes nearly never.
    pub room: (i32, i32),
    /// When it got this game or this size, and if it gave a picture since then.
    pub since: Instant,
    pub works: bool,
    /// The newest picture came during `SETTLE`. When no other one follows, it is the right one.
    early: bool,
    device: IDirect3DDevice,
    /// None: Windows does not know our window yet.
    tape: Option<Tape>,
    asked: Option<Instant>,
    /// 0 = none.
    thumb: isize,
    pane: Pane,
}

/// The size of the pictures for a game with this size. The graphics card cannot make a very small part of them large.
fn room_for(now: (i32, i32), game: (i32, i32)) -> (i32, i32) {
    let all = (now.0.max(game.0), now.1.max(game.1));
    if all.0 > game.0 * 7 || all.1 > game.1 * 7 { game } else { all }
}

/// Until `aim` gives the new size, the game can fit into the old one (`fit`). Is the shape nearly the same? Then nobody sees it.
pub fn alike(a: (i32, i32), b: (i32, i32)) -> bool {
    let (p, q) = (a.0 as i64 * b.1 as i64, b.0 as i64 * a.1 as i64);
    (p - q).abs() * 8 < p.max(q)
}

/// After a change, the next pictures can still show the old game, or nothing. But when all screens stand still, there is
/// only one picture, and it comes in this time.
const SETTLE: Duration = Duration::from_millis(50);

impl Mirror {
    /// One is enough for the life of the recorder. It has no game at first. `room` = the size of the screen.
    pub unsafe fn new(device: &ID3D11Device, room: (i32, i32)) -> Result<Mirror> {
        // The second time, the class is there already.
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(on_message), lpszClassName: CLASS, ..Default::default() });
        // At the right of all screens. Windows does not record a window with an owner or with the style of a tool window.
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN) + 100;
        let pane = Pane(CreateWindowExW(WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("OpenClip"), WS_POPUP, x, 0, room.0, room.1, None, None, None, None)?);
        let _ = ShowWindow(pane.0, SW_SHOWNOACTIVATE);
        let device = CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;
        Ok(Mirror { game: 0, size: (0, 0), room, since: Instant::now(), works: false, early: false, device, tape: None, asked: None, thumb: 0, pane })
    }

    /// From now on show this game, with this size.
    pub unsafe fn aim(&mut self, game: isize, size: (i32, i32)) -> Result<()> {
        // The same game with another size keeps its connection. A new one is black for some time (measured: 0.4 s) while
        // Windows shows the animation of a window that opens.
        if self.game != game && self.thumb != 0 {
            let _ = DwmUnregisterThumbnail(std::mem::take(&mut self.thumb));
        }
        (self.game, self.size, self.since, self.works, self.early) = (game, size, Instant::now(), false, false);
        if self.thumb == 0 {
            self.thumb = DwmRegisterThumbnail(self.pane.0, HWND(game as *mut _))?;
        }
        self.fit()?;
        let room = room_for(self.room, size);
        if room != self.room {
            self.room = room;
            SetWindowPos(self.pane.0, None, 0, 0, room.0, room.1, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE)?;
            if let Some(t) = self.tape.as_mut() {
                if let Some(f) = t.frame.take() {
                    let _ = f.Close();
                }
                t.pool.Recreate(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, SizeInt32 { Width: room.0, Height: room.1 })?;
            }
        }
        Ok(())
    }

    /// The screen is recorded for a time. Our window stays, but it shows nothing, so there are no pictures. After it, `aim`.
    pub unsafe fn rest(&mut self) {
        if self.thumb != 0 {
            let _ = DwmUnregisterThumbnail(std::mem::take(&mut self.thumb));
        }
        (self.game, self.size, self.works, self.early) = (0, (0, 0), false, false);
    }

    /// The game was away, for example minimized, and is back with the same size. The second picture after that can be black.
    pub fn back(&mut self) {
        (self.since, self.early) = (Instant::now(), false);
    }

    /// Fit the game into its place in the picture. Windows does this one time, and does not do it again when the game gets
    /// another size.
    pub unsafe fn fit(&self) -> Result<()> {
        let size = self.size;
        DwmUpdateThumbnailProperties(self.thumb, &DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_RECTDESTINATION | DWM_TNP_SOURCECLIENTAREAONLY,
            rcDestination: RECT { left: 0, top: 0, right: size.0, bottom: size.1 },
            opacity: 255,
            fVisible: true.into(),
            fSourceClientAreaOnly: true.into(),
            ..Default::default()
        })
    }

    /// Windows refuses to record a new window for some time (measured: 2 to 620 ms). So this is tried again and again, and
    /// the recorder never waits for it.
    unsafe fn start(&self) -> Result<Tape> {
        let item: GraphicsCaptureItem = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForWindow(self.pane.0)?;
        // Not in the taskbar and not in Alt+Tab. Windows goes on with a window that is cloaked later.
        DwmSetWindowAttribute(self.pane.0, DWMWA_CLOAK, &BOOL(1) as *const _ as *const _, 4)?;
        // The size of the item is 0 for such a window, so it gets the right one from us.
        let area = SizeInt32 { Width: self.room.0, Height: self.room.1 };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, area)?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        session.StartCapture()?;
        Ok(Tape { pool, session, frame: None })
    }

    /// Call this in each pass, also without a game: a window that does not answer stops programs that send a message to
    /// all windows.
    pub unsafe fn live(&mut self) {
        let mut m = MSG::default();
        while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&m);
        }
        if self.tape.is_none() && self.asked.map_or(true, |t| t.elapsed() > Duration::from_millis(30)) {
            self.asked = Some(Instant::now());
            self.tape = self.start().ok();
        }
    }

    /// The newest picture, if there is a new one. It stays valid until the next one.
    /// During `check`, the last picture is still valid too.
    pub unsafe fn take(&mut self, check: impl FnOnce(&ID3D11Texture2D)) -> Option<ID3D11Texture2D> {
        self.live();
        let old = self.since.elapsed() < SETTLE;
        let tape = self.tape.as_mut()?;
        let mut got = std::mem::take(&mut self.early);
        let mut last = None;
        // Two is all that there can be. Hold the old one until after the comparison.
        for _ in 0..2 {
            let Ok(f) = tape.pool.TryGetNextFrame() else { break };
            got = true;
            last = tape.frame.replace(f);
            if last.is_some() {
                break;
            }
        }
        self.early = old && got;
        let new = tape.frame.as_ref().filter(|_| got && !old).and_then(|f| f.Surface().ok()?.cast::<IDirect3DDxgiInterfaceAccess>().ok()?.GetInterface().ok());
        if got && !old && new.is_none() {
            // Could not read it. Keep the last good picture for the next comparison.
            std::mem::swap(&mut last, &mut tape.frame);
        }
        if let Some(last) = last {
            if let Some(t) = &new {
                check(t);
            }
            let _ = last.Close();
        }
        self.works |= new.is_some();
        new
    }

    /// False: the desktop of Windows started again, and the thumbnail is gone.
    pub unsafe fn alive(&self) -> bool {
        self.thumb == 0 || DwmQueryThumbnailSourceSize(self.thumb).is_ok()
    }
}

/// The game has the screen for itself (exclusive full screen). Then Windows has no picture of its window. No other
/// window can be over it, so the picture of the screen is right.
pub unsafe fn exclusive(game: isize) -> bool {
    GetForegroundWindow().0 as isize == game && SHQueryUserNotificationState().is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN)
}

/// The mouse pointer over the game: its number, and the place of its hot spot in the picture. None: it is hidden, or over
/// another window.
pub unsafe fn pointer(game: isize, place: Area) -> Option<(isize, i32, i32)> {
    let mut c = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
    GetCursorInfo(&mut c).ok()?;
    let POINT { x, y } = c.ptScreenPos;
    let inside = x >= place[0] && y >= place[1] && x < place[2] && y < place[3];
    if c.flags != CURSOR_SHOWING || c.hCursor.is_invalid() || !inside || GetAncestor(WindowFromPoint(c.ptScreenPos), GA_ROOT).0 as isize != game {
        return None;
    }
    Some((c.hCursor.0 as isize, x - place[0], y - place[1]))
}

/// The picture of a mouse pointer, in the format that the screen duplication uses.
pub struct Shape {
    pub w: usize,
    pub h: usize,
    pub hot: (i32, i32),
    pub mono: bool,
    pub masked: bool,
    pub pitch: usize,
    pub bytes: Vec<u8>,
}

pub unsafe fn shape(cursor: isize) -> Option<Shape> {
    let mut i = ICONINFO::default();
    GetIconInfo(HICON(cursor as *mut _), &mut i).ok()?;
    // Four bytes for each pixel, the first row at the top.
    let read = |b: HBITMAP| {
        let mut d = BITMAP::default();
        if b.is_invalid() || GetObjectW(b, std::mem::size_of::<BITMAP>() as i32, Some(&mut d as *mut _ as *mut _)) == 0 {
            return None;
        }
        let (w, h) = (d.bmWidth, d.bmHeight.abs());
        if w < 1 || h < 1 || w > 1024 || h > 2048 {
            return None;
        }
        let head = BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() };
        let mut info = BITMAPINFO { bmiHeader: head, ..Default::default() };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let dc = GetDC(None);
        let rows = GetDIBits(dc, b, 0, h as u32, Some(px.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
        ReleaseDC(None, dc);
        (rows == h).then_some((w as usize, h as usize, px))
    };
    let (mask, colour) = (read(i.hbmMask), read(i.hbmColor));
    let _ = DeleteObject(i.hbmMask);
    if !i.hbmColor.is_invalid() {
        let _ = DeleteObject(i.hbmColor);
    }
    let hot = (i.xHotspot as i32, i.yHotspot as i32);
    let (mw, mh, mask) = mask?;
    if let Some((w, h, mut px)) = colour {
        // An old pointer has no alpha. Then the mask tells which pixels keep the screen.
        let masked = px.chunks_exact(4).all(|p| p[3] == 0);
        if masked {
            if (mw, mh) != (w, h) {
                return None;
            }
            px.chunks_exact_mut(4).zip(mask.chunks_exact(4)).for_each(|(p, m)| p[3] = if m[0] > 0 { 255 } else { 0 });
        }
        return Some(Shape { w, h, hot, mono: false, masked, pitch: w * 4, bytes: px });
    }
    // Without colours: both masks are in one picture, one below the other. One bit for each pixel.
    let pitch = mw.div_ceil(8);
    let mut bytes = vec![0u8; pitch * mh];
    for (n, _) in mask.chunks_exact(4).enumerate().filter(|(_, p)| p[0] > 0) {
        bytes[n / mw * pitch + n % mw / 8] |= 0x80 >> (n % mw % 8);
    }
    Some(Shape { w: mw, h: mh / 2, hot, mono: true, masked: false, pitch, bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_for_games() {
        let screen = (1920, 1080);
        assert_eq!(room_for(screen, (1280, 720)), screen);
        assert_eq!(room_for(screen, (2560, 720)), (2560, 1080));
        assert_eq!(room_for((7680, 2160), (640, 480)), (640, 480));
    }

    #[test]
    fn alike_shapes() {
        assert!(alike((1280, 720), (1920, 1080)));
        assert!(alike((1280, 720), (1220, 718)));
        assert!(!alike((1920, 1080), (800, 600)));
    }

    /// The mirror gives a picture for each size. Windows can need some time for the first one.
    /// The "game" is a window of this test at the right of all screens.
    #[test]
    #[ignore]
    fn each_size_works() {
        use windows::Win32::Graphics::{Direct3D::*, Direct3D11::*};
        unsafe {
            let mut d = None;
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, None, D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut d), None, None).unwrap();
            let d = d.unwrap();
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(on_message), lpszClassName: CLASS, hbrBackground: CreateSolidBrush(windows::Win32::Foundation::COLORREF(0xff00)), ..Default::default() });
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN) + 3000;
            let game = Pane(CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, CLASS, None, WS_POPUP, x, 0, 800, 600, None, None, None, None).unwrap());
            let _ = ShowWindow(game.0, SW_SHOWNOACTIVATE);
            let card: windows::Win32::Graphics::Dxgi::IDXGIAdapter3 = d.cast::<IDXGIDevice>().unwrap().GetAdapter().unwrap().cast().unwrap();
            let context = d.GetImmediateContext().unwrap();
            let memory = || {
                context.Flush();
                let mut i = Default::default();
                card.QueryVideoMemoryInfo(0, windows::Win32::Graphics::Dxgi::DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut i).unwrap();
                i.CurrentUsage as i64 >> 20
            };
            let mut used = vec![];
            let mut m = Mirror::new(&d, (1920, 1080)).unwrap();
            let (mut none, mut ms) = (0, vec![]);
            for i in 0..60 {
                let size = [(800, 600), (1920, 1080), (333, 777), (3840, 2160)][i % 4];
                m.aim(game.0 .0 as isize, size).unwrap();
                while m.take(|_| {}).is_none() && m.since.elapsed().as_millis() < 2000 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                if i % 12 == 11 { used.push(memory()); }
                if m.works { ms.push(m.since.elapsed().as_millis()) } else { none += 1 }
            }
            let first = ms[0];
            ms.sort();
            println!("60 sizes, {none} without a picture, first {first} ms, then {:?} ms, at most {:?}", ms.get(ms.len() / 2), ms.iter().rev().nth(1));
            println!("video memory after each 12 sizes: {used:?} MB");
            assert_eq!(none, 0);
        }
    }

    /// The pointers of Windows have a picture, with and without colours.
    #[test]
    fn pointers() {
        unsafe {
            for id in [IDC_ARROW, IDC_IBEAM, IDC_CROSS, IDC_HAND] {
                let s = shape(LoadCursorW(None, id).unwrap().0 as isize).unwrap();
                assert!(s.w >= 16 && s.h >= 16 && s.bytes.len() == s.pitch * s.h * if s.mono { 2 } else { 1 }, "{} x {}", s.w, s.h);
                let seen = if s.mono { s.bytes.iter().any(|b| *b != s.bytes[0]) } else { s.bytes.chunks_exact(4).any(|p| (p[3] > 0) != s.masked) };
                assert!(seen && s.hot.0 < s.w as i32 && s.hot.1 < s.h as i32);
            }
        }
    }
}
