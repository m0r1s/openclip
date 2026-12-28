//! "Only the game": the picture of one window, without the windows over it.
//!
//! Windows.Graphics.Capture can record a window, but Windows 10 draws a yellow frame around it, and no program can turn
//! that off. So OpenClip does not record the game window. It makes a window of its own that nobody sees, Windows shows a
//! live thumbnail of the game in it, and OpenClip records that one. Nothing is loaded into the game.

use crate::only::Area;
use std::time::Instant;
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
    // Only `Drop` closes this window.
    if m == WM_CLOSE { LRESULT(0) } else { DefWindowProcW(h, m, w, l) }
}

/// Our window. It closes itself, also when a later step of `Mirror::new` fails.
struct Pane(HWND);

impl Drop for Pane {
    fn drop(&mut self) {
        // This also ends the thumbnail.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

pub struct Mirror {
    pub game: isize,
    pub size: (i32, i32),
    /// When it was made, and if it gave a picture since then.
    pub since: Instant,
    pub works: bool,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    /// The newest picture stays open until the next one is there. There are two in all, so Windows makes only one new
    /// picture for each one that we take, and not 240 per second.
    frame: Option<Direct3D11CaptureFrame>,
    thumb: isize,
    _pane: Pane,
}

impl Mirror {
    pub unsafe fn new(device: &ID3D11Device, game: isize, size: (i32, i32)) -> Result<Mirror> {
        // The second time, the class is there already.
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(on_message), lpszClassName: CLASS, ..Default::default() });
        // At the right of all screens. Windows does not record a window with an owner or with the style of a tool window.
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN) + 100;
        let pane = Pane(CreateWindowExW(WS_EX_LEFT, CLASS, None, WS_POPUP, x, 0, size.0, size.1, None, None, None, None)?);
        // Not in the taskbar and not in Alt+Tab.
        DwmSetWindowAttribute(pane.0, DWMWA_CLOAK, &BOOL(1) as *const _ as *const _, 4)?;
        let _ = ShowWindow(pane.0, SW_SHOWNOACTIVATE);
        let thumb = DwmRegisterThumbnail(pane.0, HWND(game as *mut _))?;
        DwmUpdateThumbnailProperties(thumb, &DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_RECTDESTINATION | DWM_TNP_SOURCECLIENTAREAONLY,
            rcDestination: RECT { left: 0, top: 0, right: size.0, bottom: size.1 },
            opacity: 255,
            fVisible: true.into(),
            fSourceClientAreaOnly: true.into(),
            ..Default::default()
        })?;
        let item: GraphicsCaptureItem = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForWindow(pane.0)?;
        let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;
        // The size of the item is 0 for such a window, so it gets the right one from us.
        let area = SizeInt32 { Width: size.0, Height: size.1 };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, area)?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        session.StartCapture()?;
        Ok(Mirror { game, size, since: Instant::now(), works: false, pool, session, frame: None, thumb, _pane: pane })
    }

    /// The newest picture, if there is a new one. It stays valid until the next one.
    pub unsafe fn take(&mut self) -> Option<ID3D11Texture2D> {
        // A window that does not answer stops programs that send a message to all windows.
        let mut m = MSG::default();
        while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&m);
        }
        let mut new = None;
        // Two is all that there can be.
        for _ in 0..2 {
            let Ok(f) = self.pool.TryGetNextFrame() else { break };
            new = f.Surface().and_then(|s| s.cast::<IDirect3DDxgiInterfaceAccess>()).and_then(|s| s.GetInterface()).ok();
            if let Some(old) = self.frame.replace(f) {
                let _ = old.Close();
            }
        }
        self.works |= new.is_some();
        new
    }

    /// False: the desktop of Windows started again, and the thumbnail is gone.
    pub unsafe fn alive(&self) -> bool {
        DwmQueryThumbnailSourceSize(self.thumb).is_ok()
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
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
