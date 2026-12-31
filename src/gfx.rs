//! Drawing base for the window and the popups: Direct2D and DirectWrite, both part of Windows.
//! Everything goes through `Canvas`, so the same code draws to a window and to an image file.

use crate::num::Within;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use windows::core::{w, Interface, Result};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::HICON;
use windows::Win32::Storage::Compression::*;

/// Colour: 0xRRGGBB and opacity.
#[derive(Clone, Copy, PartialEq)]
pub struct C(pub u32, pub f32);

// The layers, from the back to the front. Each one is a little lighter than the one below it, never darker.
// What lies on a layer (buttons, fields, tracks) has no colour of its own: it is a thin white tint, see `tint`.
pub const FRAME: C = C(0x000000, 1.0);
pub const PANEL: C = C(0x0a0a0a, 1.0);
pub const SHEET: C = C(0x111111, 1.0);
pub const POPUP: C = C(0x161616, 1.0);
/// A field on the panel as a full colour, for places where nothing may show through.
pub const WELL: C = C(0x111111, 1.0);
pub const TEXT: C = C(0xf5f5f5, 1.0);
pub const SUB: C = C(0xa3a3a3, 1.0);
pub const DIM: C = C(0x6e6e6e, 1.0);
pub const WHITE: C = C(0xffffff, 1.0);
pub const INK: C = C(0x0a0a0a, 1.0);

/// The corners, as in Windows 11: surfaces and pictures, and the controls on them.
pub const BIG: f32 = 8.0;
pub const SMALL: f32 = 4.0;

/// `flat` with this value is the mark of a choice.
pub const CHOSEN: f32 = 1.2;

/// Errors only: something did not work.
pub const RED: C = C(0xff5c55, 1.0);

/// The colour between `a` (k = 0) and `b` (k = 1).
pub fn mix(a: C, b: C, k: f32) -> C {
    let k = k.within(0.0, 1.0);
    let f = |s: u32| {
        let (x, y) = ((a.0 >> s & 255) as f32, (b.0 >> s & 255) as f32);
        ((x + (y - x) * k).round() as u32) << s
    };
    C(f(16) | f(8) | f(0), a.1 + (b.1 - a.1) * k)
}

/// The two weights of the font of the program. License: `docs/funnel-display-license.txt`.
const FONTS: [usize; 2] = [include_bytes!("../assets/funnel-400.ttf").len(), include_bytes!("../assets/funnel-600.ttf").len()];

/// Both weights, one after the other. `build.rs` compressed them: they are 39 KB smaller in the program file.
unsafe fn unpack_fonts() -> Result<Vec<u8>> {
    let small = include_bytes!(concat!(env!("OUT_DIR"), "/fonts.bin"));
    let mut all = vec![0u8; FONTS[0] + FONTS[1]];
    let mut h = DECOMPRESSOR_HANDLE::default();
    CreateDecompressor(COMPRESS_ALGORITHM_LZMS, None, &mut h)?;
    let done = Decompress(h, Some(small.as_ptr() as *const _), small.len(), Some(all.as_mut_ptr() as *mut _), all.len(), None);
    let _ = CloseDecompressor(h);
    done.map(|_| all)
}

unsafe fn own_font(dw: &IDWriteFactory) -> Result<IDWriteFontCollection> {
    let f: IDWriteFactory5 = dw.cast()?;
    let loader = f.CreateInMemoryFontFileLoader()?;
    f.RegisterFontFileLoader(&loader)?;
    let set = f.CreateFontSetBuilder()?;
    let all = unpack_fonts()?;
    let (thin, bold) = all.split_at(FONTS[0]);
    // Without an owner, DirectWrite makes its own copy of the data.
    for d in [thin, bold] {
        let file = loader.CreateInMemoryFontFileReference(&f, d.as_ptr() as *const _, d.len() as u32, None)?;
        set.AddFontFile(&file)?;
    }
    f.CreateFontCollectionFromFontSet(&set.CreateFontSet()?)?.cast()
}

pub fn wa(a: f32) -> C {
    C(0xffffff, a)
}

fn cf(c: C) -> D2D1_COLOR_F {
    let f = |s: u32| ((c.0 >> s) & 255) as f32 / 255.0;
    D2D1_COLOR_F { r: f(16), g: f(8), b: f(0), a: c.1 }
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct R {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub fn r(x: f32, y: f32, w: f32, h: f32) -> R {
    R { x, y, w, h }
}

impl R {
    pub fn has(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
    pub fn grow(&self, d: f32) -> R {
        r(self.x - d, self.y - d, self.w + 2.0 * d, self.h + 2.0 * d)
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    fn d2(&self) -> D2D_RECT_F {
        D2D_RECT_F { left: self.x, top: self.y, right: self.x + self.w, bottom: self.y + self.h }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Al {
    L,
    C,
    R,
}

#[derive(Clone, Copy, PartialEq)]
enum Icon {
    Line,
    Fill,
    Both,
}

/// Pixels in memory (BGRA). The Direct2D copy is made when it is drawn.
#[derive(Clone)]
pub struct Img {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

pub struct Gfx {
    pub d2d: ID2D1Factory,
    dw: IDWriteFactory,
    /// None on old Windows versions. Then the text is in Segoe UI.
    font: Option<IDWriteFontCollection>,
    pub wic: IWICImagingFactory,
    formats: RefCell<HashMap<(u32, bool, u8), IDWriteTextFormat>>,
    native: RefCell<Option<IDWriteTextFormat>>,
    icons: RefCell<HashMap<usize, ID2D1PathGeometry>>,
    round: ID2D1StrokeStyle,
}

impl Gfx {
    pub unsafe fn new() -> Result<Gfx> {
        let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let round = d2d.CreateStrokeStyle(
            &D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 10.0,
                dashStyle: D2D1_DASH_STYLE_SOLID,
                dashOffset: 0.0,
            },
            None,
        )?;
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        Ok(Gfx {
            d2d,
            font: own_font(&dw).ok(),
            dw,
            wic: CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?,
            formats: Default::default(),
            native: Default::default(),
            icons: Default::default(),
            round,
        })
    }

    unsafe fn format(&self, size: f32, bold: bool, al: Al) -> IDWriteTextFormat {
        let key = ((size * 10.0) as u32, bold, al as u8);
        if let Some(f) = self.formats.borrow().get(&key) {
            return f.clone();
        }
        let weight = if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
        let f = self
            .dw
            .CreateTextFormat(if self.font.is_some() { w!("Funnel Display") } else { w!("Segoe UI") }, self.font.as_ref(), weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))
            .expect("text format");
        let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let _ = f.SetTextAlignment(match al {
            Al::L => DWRITE_TEXT_ALIGNMENT_LEADING,
            Al::C => DWRITE_TEXT_ALIGNMENT_CENTER,
            Al::R => DWRITE_TEXT_ALIGNMENT_TRAILING,
        });
        if let Ok(sign) = self.dw.CreateEllipsisTrimmingSign(&f) {
            let _ = f.SetTrimming(&DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 }, &sign);
        }
        self.formats.borrow_mut().insert(key, f.clone());
        f
    }

    pub unsafe fn text_width(&self, t: &str, size: f32, bold: bool) -> f32 {
        let s: Vec<u16> = t.encode_utf16().collect();
        let Ok(l) = self.dw.CreateTextLayout(&s, &self.format(size, bold, Al::L), 4000.0, 100.0) else { return 0.0 };
        let mut m = DWRITE_TEXT_METRICS::default();
        let _ = l.GetMetrics(&mut m);
        m.widthIncludingTrailingWhitespace.ceil()
    }

    unsafe fn line(&self, t: &[u16], size: f32, bold: bool) -> Option<IDWriteTextLayout> {
        self.dw.CreateTextLayout(t, &self.format(size, bold, Al::L), 4000.0, 100.0).ok()
    }

    /// Where the letter `pos` starts, from the left end of the text.
    pub unsafe fn text_at(&self, t: &[u16], size: f32, bold: bool, pos: u32) -> f32 {
        let (mut x, mut y, mut m) = (0.0, 0.0, DWRITE_HIT_TEST_METRICS::default());
        if let Some(l) = self.line(t, size, bold) {
            let _ = l.HitTestTextPosition(pos, false, &mut x, &mut y, &mut m);
        }
        x
    }

    /// The place between two letters that is nearest to `x`.
    pub unsafe fn text_hit(&self, t: &[u16], size: f32, bold: bool, x: f32) -> u32 {
        let (mut after, mut inside, mut m) = (Default::default(), Default::default(), DWRITE_HIT_TEST_METRICS::default());
        match self.line(t, size, bold) {
            Some(l) if !t.is_empty() && l.HitTestPoint(x, 50.0, &mut after, &mut inside, &mut m).is_ok() => m.textPosition + if after.as_bool() { m.length } else { 0 },
            _ => 0,
        }
    }

    unsafe fn icon(&self, path: &'static str) -> Option<ID2D1PathGeometry> {
        let key = path.as_ptr() as usize;
        if let Some(g) = self.icons.borrow().get(&key) {
            return Some(g.clone());
        }
        let g = svg_path(&self.d2d, path).ok()?;
        self.icons.borrow_mut().insert(key, g.clone());
        Some(g)
    }

    /// An image in memory to draw on, `scale` 1.0 = 96 DPI. Sizes are in pixels.
    pub unsafe fn offscreen(&self, w: u32, h: u32, scale: f32) -> Result<(IWICBitmap, Surface)> {
        let bmp = self.wic.CreateBitmap(w, h, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
        let rt = self.d2d.CreateWicBitmapRenderTarget(&bmp, &props(scale * 96.0))?;
        Ok((bmp, Surface::new(rt)?))
    }

    /// Draw something of the size `w` x `h` and get its pixels.
    pub unsafe fn picture(&self, w: f32, h: f32, scale: f32, f: impl FnOnce(&Canvas)) -> Option<(Vec<u8>, usize, usize)> {
        let (pw, ph) = ((w * scale).round() as u32, (h * scale).round() as u32);
        if pw == 0 || ph == 0 {
            return None;
        }
        let (bmp, s) = self.offscreen(pw, ph, scale).ok()?;
        s.rt.BeginDraw();
        s.rt.Clear(None);
        f(&s.canvas(self));
        s.rt.EndDraw(None, None).ok()?;
        let mut px = vec![0; (pw * ph * 4) as usize];
        bmp.CopyPixels(std::ptr::null(), pw * 4, &mut px).ok()?;
        Some((px, pw as usize, ph as usize))
    }

    /// The pixels of a square icon with multiplied alpha, and its size.
    pub unsafe fn icon_pixels(&self, icon: HICON) -> Result<(Vec<u8>, usize)> {
        let bmp = WICConvertBitmapSource(&GUID_WICPixelFormat32bppPBGRA, &self.wic.CreateBitmapFromHICON(icon)?)?;
        let (mut w, mut h) = (0, 0);
        bmp.GetSize(&mut w, &mut h)?;
        let mut px = vec![0; (w * h * 4) as usize];
        bmp.CopyPixels(std::ptr::null(), w * 4, &mut px)?;
        Ok((px, w as usize))
    }

    #[cfg(test)]
    pub unsafe fn save_png(&self, bmp: &IWICBitmap, path: &std::path::Path) -> Result<()> {
        use windows::{core::HSTRING, Win32::Foundation::GENERIC_WRITE};
        let stream = self.wic.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0)?;
        let enc = self.wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        enc.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.unwrap();
        frame.Initialize(None)?;
        let (mut w, mut h) = (0, 0);
        bmp.GetSize(&mut w, &mut h)?;
        frame.SetSize(w, h)?;
        let mut pf = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut pf)?;
        frame.WriteSource(bmp, std::ptr::null())?;
        frame.Commit()?;
        enc.Commit()
    }
}

fn props(dpi: f32) -> D2D1_RENDER_TARGET_PROPERTIES {
    D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: dpi,
        dpiY: dpi,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
    }
}

/// A place to draw, with the objects that belong to it.
pub struct Surface {
    pub rt: ID2D1RenderTarget,
    pub hwnd_rt: Option<ID2D1HwndRenderTarget>,
    brush: ID2D1SolidColorBrush,
    grain: ID2D1BitmapBrush,
    bitmaps: RefCell<HashMap<String, ID2D1Bitmap>>,
    /// The image that is on its way to the graphics card, and how many of its lines are there.
    coming: RefCell<Option<(String, ID2D1Bitmap, u32)>>,
    /// Gradients by their two colours. To make one costs much more than to use one.
    gradients: RefCell<HashMap<[u32; 4], ID2D1LinearGradientBrush>>,
    /// Zero point and size of all drawing.
    at: Cell<(f32, f32, f32)>,
    /// Opacity of all drawing.
    alpha: Cell<f32>,
    /// Now drawing on the grain of the frame, see `tint`.
    pub grainy: Cell<bool>,
    /// The last picture of the window, for a soft change to the next one.
    old: RefCell<Option<ID2D1Bitmap>>,
}

impl Surface {
    pub unsafe fn new(rt: ID2D1RenderTarget) -> Result<Surface> {
        let brush = rt.CreateSolidColorBrush(&cf(WHITE), None)?;
        // Grain: fixed random dots, white and black, in a 256 pixel tile. One pixel stays one pixel at all scales.
        const N: usize = 256;
        let mut px = vec![0u8; N * N * 4];
        let mut s = 0x9e3779b9u32;
        for p in px.chunks_exact_mut(4) {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            let v = (s >> 8 & 255) as i32 - 128;
            let a = (v.unsigned_abs() / 4) as u8;
            let c = if v > 0 { a } else { 0 };
            p.copy_from_slice(&[c, c, c, a]);
        }
        let (mut dx, mut dy) = (96.0, 96.0);
        rt.GetDpi(&mut dx, &mut dy);
        let tile = bitmap(&rt, N as u32, N as u32, Some(&px), D2D1_ALPHA_MODE_PREMULTIPLIED, (dx, dy))?;
        let grain = rt.CreateBitmapBrush(
            &tile,
            Some(&D2D1_BITMAP_BRUSH_PROPERTIES {
                extendModeX: D2D1_EXTEND_MODE_WRAP,
                extendModeY: D2D1_EXTEND_MODE_WRAP,
                interpolationMode: D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            }),
            None,
        )?;
        Ok(Surface { rt, hwnd_rt: None, brush, grain, bitmaps: Default::default(), coming: Default::default(), gradients: Default::default(), at: Cell::new((0.0, 0.0, 1.0)), alpha: Cell::new(1.0), grainy: Cell::new(false), old: Default::default() })
    }

    pub unsafe fn for_window(g: &Gfx, hwnd: HWND, w: u32, h: u32, dpi: f32) -> Result<Surface> {
        let hp = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: D2D_SIZE_U { width: w.max(1), height: h.max(1) },
            // Keep the picture for `keep`. The window waits for the screen itself (`DwmFlush`).
            presentOptions: D2D1_PRESENT_OPTIONS_RETAIN_CONTENTS | D2D1_PRESENT_OPTIONS_IMMEDIATELY,
        };
        let h = g.d2d.CreateHwndRenderTarget(&props(dpi), &hp)?;
        let mut s = Surface::new(h.cast()?)?;
        s.hwnd_rt = Some(h);
        Ok(s)
    }

    pub fn forget(&self, key: &str) {
        self.bitmaps.borrow_mut().remove(key);
        self.coming.borrow_mut().take_if(|c| c.0 == key);
    }

    /// Keep the picture that is on the surface now.
    pub unsafe fn keep(&self) {
        let (mut dx, mut dy) = (96.0, 96.0);
        self.rt.GetDpi(&mut dx, &mut dy);
        let p = D2D1_BITMAP_PROPERTIES { pixelFormat: self.rt.GetPixelFormat(), dpiX: dx, dpiY: dy };
        let new = self.rt.CreateBitmap(self.rt.GetPixelSize(), None, 0, &p);
        *self.old.borrow_mut() = new.ok().filter(|b| b.CopyFromRenderTarget(None, &self.rt, None).is_ok());
    }

    pub fn drop_old(&self) {
        *self.old.borrow_mut() = None;
    }

    pub fn canvas<'a>(&'a self, g: &'a Gfx) -> Canvas<'a> {
        Canvas { s: self, g }
    }
}

unsafe fn bitmap(rt: &ID2D1RenderTarget, w: u32, h: u32, px: Option<&[u8]>, alpha: D2D1_ALPHA_MODE, dpi: (f32, f32)) -> Result<ID2D1Bitmap> {
    assert!(px.map_or(true, |p| p.len() >= (w * h * 4) as usize));
    let p = D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: alpha }, dpiX: dpi.0, dpiY: dpi.1 };
    rt.CreateBitmap(D2D_SIZE_U { width: w, height: h }, px.map(|p| p.as_ptr() as *const _), if px.is_some() { w * 4 } else { 0 }, &p)
}

pub struct Canvas<'a> {
    pub s: &'a Surface,
    pub g: &'a Gfx,
}

fn rr(b: R, rad: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT { rect: b.d2(), radiusX: rad, radiusY: rad }
}

fn pt(x: f32, y: f32) -> D2D_POINT_2F {
    D2D_POINT_2F { x, y }
}

impl Canvas<'_> {
    unsafe fn b(&self, c: C) -> &ID2D1SolidColorBrush {
        self.s.brush.SetColor(&self.cf(c));
        &self.s.brush
    }

    fn cf(&self, c: C) -> D2D1_COLOR_F {
        cf(C(c.0, c.1 * self.s.alpha.get()))
    }

    unsafe fn place(&self, p: (f32, f32, f32)) {
        self.s.at.set(p);
        self.s.rt.SetTransform(&Matrix3x2 { M11: p.2, M12: 0.0, M21: 0.0, M22: p.2, M31: p.0, M32: p.1 });
    }

    /// Move the zero point of all drawing.
    #[cfg(test)]
    pub unsafe fn set_origin(&self, x: f32, y: f32) {
        self.place((x, y, 1.0));
    }

    /// Draw a group with opacity `a`, moved by `dy`, and with size `k` around the middle of `b`.
    pub unsafe fn group(&self, a: f32, dy: f32, k: f32, b: R, f: impl FnOnce()) {
        let old = self.enter(a, dy, k, b);
        f();
        self.leave(old);
    }

    unsafe fn enter(&self, a: f32, dy: f32, k: f32, b: R) -> ((f32, f32, f32), f32) {
        let (p, old) = (self.s.at.get(), self.s.alpha.get());
        let (cx, cy) = (b.x + b.w / 2.0, b.y + b.h / 2.0);
        self.s.alpha.set(old * a.within(0.0, 1.0));
        self.place((p.0 + p.2 * (cx - cx * k), p.1 + p.2 * (cy - cy * k + dy), p.2 * k));
        (p, old)
    }

    unsafe fn leave(&self, old: ((f32, f32, f32), f32)) {
        self.place(old.0);
        self.s.alpha.set(old.1);
    }

    /// Draw a group moved to the side by `dx`.
    pub unsafe fn moved(&self, dx: f32, f: impl FnOnce()) {
        let p = self.s.at.get();
        self.place((p.0 + p.2 * dx, p.1, p.2));
        f();
        self.place(p);
    }

    /// The part `b` of the picture from `keep`, over the new one.
    pub unsafe fn old(&self, b: R, a: f32, dx: f32) {
        if let Some(o) = &*self.s.old.borrow() {
            self.s.rt.DrawBitmap(o, Some(&r(b.x + dx, b.y, b.w, b.h).d2()), a, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, Some(&b.d2()));
        }
    }

    pub unsafe fn clear(&self, c: C) {
        self.s.rt.Clear(Some(&cf(c)));
    }

    pub unsafe fn fill(&self, b: R, rad: f32, c: C) {
        if rad <= 0.0 {
            self.s.rt.FillRectangle(&b.d2(), self.b(c));
        } else {
            self.s.rt.FillRoundedRectangle(&rr(b, rad), self.b(c));
        }
    }

    unsafe fn vertical(&self, b: R, top: C, bottom: C) -> Option<ID2D1LinearGradientBrush> {
        // The opacity of the group goes to the brush. So a fade needs no new gradient.
        let step = |a: f32| (a * 255.0).round();
        let key = [top.0, step(top.1) as u32, bottom.0, step(bottom.1) as u32];
        let have = self.s.gradients.borrow().get(&key).cloned();
        let g = match have {
            Some(g) => g,
            None => {
                let col = |c: C| cf(C(c.0, step(c.1) / 255.0));
                let stops = [D2D1_GRADIENT_STOP { position: 0.0, color: col(top) }, D2D1_GRADIENT_STOP { position: 1.0, color: col(bottom) }];
                let c = self.s.rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok()?;
                let g = self.s.rt.CreateLinearGradientBrush(&D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES::default(), None, &c).ok()?;
                let mut m = self.s.gradients.borrow_mut();
                if m.len() > 300 {
                    m.clear();
                }
                m.insert(key, g.clone());
                g
            }
        };
        g.SetStartPoint(pt(b.x, b.y));
        g.SetEndPoint(pt(b.x, b.bottom()));
        g.SetOpacity(self.s.alpha.get());
        Some(g)
    }

    pub unsafe fn fill_v(&self, b: R, rad: f32, top: C, bottom: C) {
        if let Some(g) = self.vertical(b, top, bottom) {
            self.s.rt.FillRoundedRectangle(&rr(b, rad), &g);
        }
    }

    /// Darken a picture from `y` down to its lower edge, so that white text is easy to read there.
    pub unsafe fn shade(&self, b: R, rad: f32, y: f32) {
        if let Some(g) = self.vertical(r(b.x, y, b.w, b.bottom() - y), C(0, 0.0), C(0, 0.88)) {
            self.s.rt.FillRoundedRectangle(&rr(b, rad), &g);
        }
    }

    /// A 1 px line inside the edge, from the `top` colour to the `bottom` colour.
    pub unsafe fn edge(&self, b: R, rad: f32, top: C, bottom: C) {
        if let Some(g) = self.vertical(b, top, bottom) {
            self.s.rt.DrawRoundedRectangle(&rr(b.grow(-0.5), rad - 0.5), &g, 1.0, None);
        }
    }

    pub unsafe fn ring(&self, b: R, rad: f32, c: C, width: f32) {
        self.s.rt.DrawRoundedRectangle(&rr(b, rad), self.b(c), width, None);
    }

    /// Only for the two backgrounds: the window frame and the main panel.
    pub unsafe fn grain(&self, b: R, rad: f32, strength: f32) {
        self.s.grain.SetOpacity(strength * self.s.alpha.get());
        self.s.rt.FillRoundedRectangle(&rr(b, rad), &self.s.grain);
    }

    /// A soft shadow under a rounded shape, made of thin layers.
    pub unsafe fn shadow(&self, b: R, rad: f32, size: f32, strength: f32) {
        let n = (size / 1.5).ceil().max(3.0);
        for i in 0..n as i32 {
            let d = size * (1.0 - i as f32 / n);
            let q = r(b.x - d * 0.7, b.y - d * 0.35 + size * 0.3, b.w + d * 1.4, b.h + d * 1.05);
            // The outer layers are weaker, so the shadow has no visible end.
            let k = (i as f32 + 1.0) / n;
            self.fill(q, rad + d * 0.7, C(0, strength / n * 2.6 * k * k));
        }
    }

    /// The layer below shows through, `v` lighter. So it looks right on each layer, and also on another tint.
    pub unsafe fn tint(&self, b: R, rad: f32, v: f32) {
        // The grain of the frame must not show through.
        self.fill(b, rad, if self.s.grainy.get() { mix(FRAME, WHITE, v) } else { wa(v) });
    }

    /// A control: flat, with a thin outline. Only background boxes look lifted (`popup`).
    /// `k` 0 = resting, 1 = under the mouse, `CHOSEN` = the mark of a choice, 2 = pressed.
    pub unsafe fn flat(&self, b: R, rad: f32, k: f32) {
        self.tint(b, rad, 0.11 * (0.32 + 0.34 * k));
        self.ring(b.grow(-0.5), rad - 0.5, wa(0.11 + 0.05 * k), 1.0);
    }

    /// A field or track.
    pub unsafe fn sunk(&self, b: R, rad: f32) {
        self.tint(b, rad, 0.03);
        self.ring(b.grow(-0.5), rad - 0.5, wa(0.09), 1.0);
    }

    /// A box on the panel, for a group of settings.
    pub unsafe fn sheet(&self, b: R) {
        self.fill(b, BIG, SHEET);
        self.edge(b, BIG, wa(0.11), wa(0.07));
    }

    /// The top layer: menus, questions and messages. `size` and `strength` are for the shadow.
    pub unsafe fn popup(&self, b: R, size: f32, strength: f32) {
        self.shadow(b, BIG, size, strength);
        self.fill(b, BIG, POPUP);
        self.edge(b, BIG, wa(0.17), wa(0.11));
    }

    pub unsafe fn text(&self, t: &str, b: R, size: f32, bold: bool, al: Al, c: C) {
        let s: Vec<u16> = t.encode_utf16().collect();
        self.s.rt.DrawText(&s, &self.g.format(size, bold, al), &b.d2(), self.b(c), D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    }

    /// A glyph of the Windows symbol font: the real minimize, maximize and close signs.
    pub unsafe fn native_glyph(&self, ch: char, b: R, c: C) {
        let f = match &mut *self.g.native.borrow_mut() {
            Some(f) => f.clone(),
            none => {
                let Ok(f) = self.g.dw.CreateTextFormat(w!("Segoe MDL2 Assets"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 10.0, w!("en-us")) else { return };
                let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                none.insert(f).clone()
            }
        };
        let mut u = [0u16; 2];
        self.s.rt.DrawText(ch.encode_utf16(&mut u), &f, &b.d2(), self.b(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
    }

    /// A Tabler icon in the middle of `b`, alone, without text.
    pub unsafe fn icon(&self, path: &'static str, b: R, size: f32, c: C) {
        self.draw_icon(path, b, size, c, Icon::Line, 1.5);
    }

    /// A large icon, with a stronger line.
    pub unsafe fn icon_big(&self, path: &'static str, b: R, size: f32, c: C) {
        self.draw_icon(path, b, size, c, Icon::Line, 2.5);
    }

    /// The size of an icon next to a text of `text` px.
    pub fn icon_size(text: f32) -> f32 {
        (text * 1.25).round()
    }

    /// An icon next to text: always the size, the line weight and the colour of that text.
    /// It starts at `b.x`. Returns its width.
    pub unsafe fn icon_text(&self, path: &'static str, b: R, text: f32, bold: bool, c: C) -> f32 {
        let s = Self::icon_size(text);
        self.draw_icon(path, r(b.x, b.y, s, b.h), s, c, Icon::Line, text * if bold { 0.118 } else { 0.09 });
        s
    }

    /// A line through points.
    pub unsafe fn line(&self, p: &[(f32, f32)], c: C, width: f32) {
        let Ok(g) = self.g.d2d.CreatePathGeometry() else { return };
        let Ok(s) = g.Open() else { return };
        if p.len() > 1 {
            s.BeginFigure(pt(p[0].0, p[0].1), D2D1_FIGURE_BEGIN_HOLLOW);
            for q in &p[1..] {
                s.AddLine(pt(q.0, q.1));
            }
            s.EndFigure(D2D1_FIGURE_END_OPEN);
        }
        let _ = s.Close();
        self.s.rt.DrawGeometry(&g, self.b(c), width, &self.g.round);
    }

    /// An icon of the filled set: only the shape, without a line.
    pub unsafe fn icon_fill(&self, path: &'static str, b: R, size: f32, c: C) {
        self.draw_icon(path, b, size, c, Icon::Fill, 1.5);
    }

    /// The same icon as a full shape. Only for icons that are one closed line, for example the star.
    pub unsafe fn icon_full(&self, path: &'static str, b: R, size: f32, c: C) {
        self.draw_icon(path, b, size, c, Icon::Both, 1.5);
    }

    unsafe fn draw_icon(&self, path: &'static str, b: R, size: f32, c: C, how: Icon, line: f32) {
        let Some(g) = self.g.icon(path) else { return };
        let k = size / 24.0;
        let at = self.s.at.get();
        let q = k * at.2;
        let m = Matrix3x2 { M11: q, M12: 0.0, M21: 0.0, M22: q, M31: at.0 + at.2 * (b.x + (b.w - size) / 2.0), M32: at.1 + at.2 * (b.y + (b.h - size) / 2.0) };
        self.s.rt.SetTransform(&m);
        if how != Icon::Line {
            self.s.rt.FillGeometry(&g, self.b(c), None);
        }
        if how != Icon::Fill {
            self.s.rt.DrawGeometry(&g, self.b(c), line / k, &self.g.round);
        }
        self.place(at);
    }

    pub unsafe fn dot(&self, x: f32, y: f32, rad: f32, c: C) {
        self.s.rt.FillEllipse(&D2D1_ELLIPSE { point: pt(x, y), radiusX: rad, radiusY: rad }, self.b(c));
    }

    /// Fill `b` with an image. The image keeps its shape and is cut at the sides.
    /// `key` names the image, so its copy on the graphics card is used again.
    pub unsafe fn image(&self, key: &str, img: &Img, b: R, rad: f32) {
        self.image_zoom(key, img, b, rad, 1.0);
    }

    /// The part of an image behind `b`, very soft, like frosted glass. The image lies at `v`.
    /// It is made from a few points only, so it costs little also while a clip plays.
    pub unsafe fn frost(&self, img: &Img, v: R, b: R, rad: f32) {
        const CELL: f32 = 8.0;
        // The blur needs some cells around `b`.
        const MORE: usize = 6;
        let (w, h) = ((b.w / CELL).ceil() as usize + 2 * MORE, (b.h / CELL).ceil() as usize + 2 * MORE);
        if img.w == 0 || img.h == 0 || img.px.len() < (img.w * img.h * 4) as usize || v.w <= 0.0 || v.h <= 0.0 {
            return;
        }
        let mut px = vec![[0f32; 3]; w * h];
        for (i, p) in px.iter_mut().enumerate() {
            let (x, y) = ((i % w) as f32 - MORE as f32, (i / w) as f32 - MORE as f32);
            for (dx, dy) in [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)] {
                let u = (b.x + (x + dx) * CELL - v.x) / v.w * img.w as f32;
                let t = (b.y + (y + dy) * CELL - v.y) / v.h * img.h as f32;
                let at = ((t.max(0.0) as u32).min(img.h - 1) * img.w + (u.max(0.0) as u32).min(img.w - 1)) as usize * 4;
                for (sum, q) in p.iter_mut().zip(&img.px[at..at + 3]) {
                    *sum += *q as f32 / 4.0;
                }
            }
        }
        // Two times the mean of seven cells in both directions is a soft blur.
        for step in [1, w, 1, w] {
            let old = px.clone();
            for (i, p) in px.iter_mut().enumerate() {
                let (at, n) = if step == 1 { (i % w, w) } else { (i / w, h) };
                *p = [0.0; 3];
                for d in 0..7usize {
                    let k = (at + d).saturating_sub(3).min(n - 1);
                    let q = old[i + k * step - at * step];
                    (0..3).for_each(|c| p[c] += q[c] / 7.0);
                }
            }
        }
        let out: Vec<u8> = px.iter().flat_map(|p| [p[0] as u8, p[1] as u8, p[2] as u8, 255]).collect();
        let Ok(bmp) = bitmap(&self.s.rt, w as u32, h as u32, Some(&out), D2D1_ALPHA_MODE_IGNORE, (96.0, 96.0)) else { return };
        if let Ok(br) = self.s.rt.CreateBitmapBrush(&bmp, None, None) {
            let off = MORE as f32 * CELL;
            br.SetTransform(&Matrix3x2 { M11: CELL, M12: 0.0, M21: 0.0, M22: CELL, M31: b.x - off, M32: b.y - off });
            br.SetOpacity(self.s.alpha.get());
            self.s.rt.FillRoundedRectangle(&rr(b, rad), &br);
        }
    }

    /// Pixels with multiplied alpha that are new in each frame.
    pub unsafe fn pixels(&self, px: &[u8], w: usize, h: usize, b: R) {
        if let Ok(bmp) = bitmap(&self.s.rt, w as u32, h as u32, Some(px), D2D1_ALPHA_MODE_PREMULTIPLIED, (96.0, 96.0)) {
            self.s.rt.DrawBitmap(&bmp, Some(&b.d2()), self.s.alpha.get(), D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
        }
    }

    /// Bring an image to the graphics card. True: it is there. With `ms` it stops after this time, and the next call goes on.
    /// The first large image of a process costs 40 ms: the driver makes its memory for uploads. Later ones cost about 1 ms.
    pub unsafe fn load(&self, key: &str, img: &Img, ms: Option<f32>) -> bool {
        if self.s.bitmaps.borrow().contains_key(key) {
            return true;
        }
        let start = std::time::Instant::now();
        let old = self.s.coming.borrow_mut().take_if(|c| c.0 == key);
        let (bmp, mut y) = match old {
            Some(c) => (c.1, c.2),
            None => {
                let Ok(x) = bitmap(&self.s.rt, img.w, img.h, None, D2D1_ALPHA_MODE_IGNORE, (96.0, 96.0)) else { return false };
                (x, 0)
            }
        };
        // Parts of 1 MB.
        let line = img.w as usize * 4;
        let part = ((1 << 20) / line.max(1)).max(1) as u32;
        while y < img.h {
            let end = (y + part).min(img.h);
            let px = &img.px[y as usize * line..end as usize * line];
            if bmp.CopyFromMemory(Some(&D2D_RECT_U { left: 0, top: y, right: img.w, bottom: end }), px.as_ptr() as *const _, line as u32).is_err() {
                return false;
            }
            y = end;
            if y < img.h && ms.map_or(false, |m| start.elapsed().as_secs_f32() * 1000.0 > m) {
                *self.s.coming.borrow_mut() = Some((key.to_string(), bmp, y));
                return false;
            }
        }
        self.s.bitmaps.borrow_mut().insert(key.to_string(), bmp);
        true
    }

    /// The same as `image`, with the image larger inside of its place.
    pub unsafe fn image_zoom(&self, key: &str, img: &Img, b: R, rad: f32, zoom: f32) {
        if !self.load(key, img, None) {
            return;
        }
        let Some(bmp) = self.s.bitmaps.borrow().get(key).cloned() else { return };
        let k = (b.w / img.w as f32).max(b.h / img.h as f32) * zoom;
        let m = Matrix3x2 {
            M11: k,
            M12: 0.0,
            M21: 0.0,
            M22: k,
            M31: b.x + (b.w - img.w as f32 * k) / 2.0,
            M32: b.y + (b.h - img.h as f32 * k) / 2.0,
        };
        if let Ok(br) = self.s.rt.CreateBitmapBrush(&bmp, None, None) {
            br.SetTransform(&m);
            br.SetOpacity(self.s.alpha.get());
            self.s.rt.FillRoundedRectangle(&rr(b, rad), &br);
        }
    }

    /// Draw only inside a rounded shape until `unclip`.
    pub unsafe fn clip(&self, b: R, rad: f32) {
        let mask = self.g.d2d.CreateRoundedRectangleGeometry(&rr(b, rad)).ok().and_then(|g| g.cast::<ID2D1Geometry>().ok());
        let mut p = D2D1_LAYER_PARAMETERS {
            contentBounds: b.d2(),
            geometricMask: std::mem::ManuallyDrop::new(mask),
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity: 1.0,
            opacityBrush: std::mem::ManuallyDrop::new(None),
            layerOptions: D2D1_LAYER_OPTIONS_NONE,
        };
        self.s.rt.PushLayer(&p, None);
        std::mem::ManuallyDrop::drop(&mut p.geometricMask);
    }

    pub unsafe fn unclip(&self) {
        self.s.rt.PopLayer();
    }
}

/// Make a shape from SVG path data. It knows only what `icons.rs` uses: M and the small letters m l h v c a z, each
/// with its own letter and with spaces between the numbers.
unsafe fn svg_path(f: &ID2D1Factory, d: &str) -> Result<ID2D1PathGeometry> {
    let geo = f.CreatePathGeometry()?;
    let sink = geo.Open()?;
    let (mut x, mut y, mut sx, mut sy) = (0f32, 0f32, 0f32, 0f32);
    let mut open = false;
    let letters = d.bytes().filter(u8::is_ascii_alphabetic);
    for (cmd, args) in letters.zip(d.split(|c: char| c.is_ascii_alphabetic()).skip(1)) {
        let mut n = [0f32; 7];
        n.iter_mut().zip(args.split_ascii_whitespace()).for_each(|(n, t)| *n = crate::num::read(t).unwrap_or(0.0) as f32);
        if matches!(cmd, b'M' | b'm' | b'z') {
            if open {
                sink.EndFigure(if cmd == b'z' { D2D1_FIGURE_END_CLOSED } else { D2D1_FIGURE_END_OPEN });
                open = false;
            }
            (x, y) = match cmd {
                b'M' => (n[0], n[1]),
                b'm' => (x + n[0], y + n[1]),
                _ => (sx, sy),
            };
            (sx, sy) = (x, y);
            continue;
        }
        if !open {
            sink.BeginFigure(pt(x, y), D2D1_FIGURE_BEGIN_FILLED);
            open = true;
        }
        let (ox, oy) = (x, y);
        (x, y) = match cmd {
            b'h' => (x + n[0], y),
            b'v' => (x, y + n[0]),
            b'c' => (x + n[4], y + n[5]),
            b'a' => (x + n[5], y + n[6]),
            _ => (x + n[0], y + n[1]),
        };
        match cmd {
            b'c' => sink.AddBezier(&D2D1_BEZIER_SEGMENT { point1: pt(ox + n[0], oy + n[1]), point2: pt(ox + n[2], oy + n[3]), point3: pt(x, y) }),
            b'a' => sink.AddArc(&D2D1_ARC_SEGMENT {
                point: pt(x, y),
                size: D2D_SIZE_F { width: n[0], height: n[1] },
                rotationAngle: n[2],
                sweepDirection: D2D1_SWEEP_DIRECTION(n[4] as i32),
                arcSize: D2D1_ARC_SIZE(n[3] as i32),
            }),
            _ => sink.AddLine(pt(x, y)),
        }
    }
    if open {
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
    }
    sink.Close()?;
    Ok(geo)
}
