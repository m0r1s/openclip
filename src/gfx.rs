//! Drawing base for the window and the popups: Direct2D and DirectWrite, both part of Windows.
//! Everything goes through `Canvas`, so the same code draws to a window and to an image file.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use windows::core::{w, Interface, Result, PCWSTR};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{GENERIC_WRITE, HWND};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::HICON;

/// Colour: 0xRRGGBB and opacity.
#[derive(Clone, Copy, PartialEq)]
pub struct C(pub u32, pub f32);

pub const FRAME: C = C(0x080808, 1.0);
pub const PANEL: C = C(0x111111, 1.0);
pub const WELL: C = C(0x090909, 1.0);
pub const TEXT: C = C(0xf2f2f2, 1.0);
pub const SUB: C = C(0x9a9a9a, 1.0);
pub const DIM: C = C(0x6e6e6e, 1.0);
pub const WHITE: C = C(0xffffff, 1.0);
pub const INK: C = C(0x0a0a0a, 1.0);

/// Errors only: something did not work.
pub const RED: C = C(0xff5c55, 1.0);

/// The colour between `a` (k = 0) and `b` (k = 1).
pub fn mix(a: C, b: C, k: f32) -> C {
    let k = k.clamp(0.0, 1.0);
    let f = |s: u32| {
        let (x, y) = ((a.0 >> s & 255) as f32, (b.0 >> s & 255) as f32);
        ((x + (y - x) * k).round() as u32) << s
    };
    C(f(16) | f(8) | f(0), a.1 + (b.1 - a.1) * k)
}

/// The font of the program, inside the program file. License: `docs/funnel-display-license.txt`.
pub static FONTS: [&[u8]; 2] = [include_bytes!("../assets/funnel-400.ttf"), include_bytes!("../assets/funnel-600.ttf")];

unsafe fn own_font(dw: &IDWriteFactory) -> Result<IDWriteFontCollection> {
    let f: IDWriteFactory5 = dw.cast()?;
    let loader = f.CreateInMemoryFontFileLoader()?;
    f.RegisterFontFileLoader(&loader)?;
    let set = f.CreateFontSetBuilder()?;
    for d in FONTS {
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
    native: RefCell<HashMap<u32, IDWriteTextFormat>>,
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

    pub unsafe fn save_png(&self, bmp: &IWICBitmap, path: &std::path::Path) -> Result<()> {
        let name: Vec<u16> = path.display().to_string().encode_utf16().chain([0]).collect();
        let stream = self.wic.CreateStream()?;
        stream.InitializeFromFilename(PCWSTR(name.as_ptr()), GENERIC_WRITE.0)?;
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
        let tile = rt.CreateBitmap(
            D2D_SIZE_U { width: N as u32, height: N as u32 },
            Some(px.as_ptr() as *const _),
            (N * 4) as u32,
            &D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: dx,
                dpiY: dy,
            },
        )?;
        let grain = rt.CreateBitmapBrush(
            &tile,
            Some(&D2D1_BITMAP_BRUSH_PROPERTIES {
                extendModeX: D2D1_EXTEND_MODE_WRAP,
                extendModeY: D2D1_EXTEND_MODE_WRAP,
                interpolationMode: D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            }),
            None,
        )?;
        Ok(Surface { rt, hwnd_rt: None, brush, grain, bitmaps: Default::default(), coming: Default::default(), gradients: Default::default(), at: Cell::new((0.0, 0.0, 1.0)), alpha: Cell::new(1.0), old: Default::default() })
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
    pub unsafe fn set_origin(&self, x: f32, y: f32) {
        self.place((x, y, 1.0));
    }

    /// Draw a group with opacity `a`, moved by `dy`, and with size `k` around the middle of `b`.
    pub unsafe fn group(&self, a: f32, dy: f32, k: f32, b: R, f: impl FnOnce()) {
        let (p, old) = (self.s.at.get(), self.s.alpha.get());
        let (cx, cy) = (b.x + b.w / 2.0, b.y + b.h / 2.0);
        self.s.alpha.set(old * a.clamp(0.0, 1.0));
        self.place((p.0 + p.2 * (cx - cx * k), p.1 + p.2 * (cy - cy * k + dy), p.2 * k));
        f();
        self.place(p);
        self.s.alpha.set(old);
    }

    /// Draw a group moved to the side by `dx`.
    pub unsafe fn moved(&self, dx: f32, f: impl FnOnce()) {
        let p = self.s.at.get();
        self.place((p.0 + p.2 * dx, p.1, p.2));
        f();
        self.place(p);
    }

    pub unsafe fn keep(&self) {
        self.s.keep();
    }

    pub fn drop_old(&self) {
        self.s.drop_old();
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

    /// A control: flat, with a thin outline. Only background boxes look lifted (`raised`).
    /// `k` 0 = resting, 1 = under the mouse.
    pub unsafe fn flat(&self, b: R, rad: f32, k: f32) {
        // Solid, so the grain of the background does not show through.
        let v = (0x1d as f32 + 13.0 * k).round() as u32;
        self.fill(b, rad, C(v << 16 | v << 8 | v, 1.0));
        self.ring(b.grow(-0.5), rad - 0.5, wa(0.13 + 0.12 * k), 1.0);
    }

    /// A lifted box: shadow, light from the top, bright top edge.
    /// `k` 0 = resting, 1 = under the mouse.
    pub unsafe fn raised(&self, b: R, rad: f32, k: f32) {
        self.shadow(b, rad, 5.0 + 5.0 * k, 0.5);
        let u = |v: u32| v << 16 | v << 8 | v;
        let d = (k * 9.0) as u32;
        self.fill_v(b, rad, C(u(0x25 + d), 1.0), C(u(0x1a + d), 1.0));
        self.edge(b, rad, wa(0.20 + 0.10 * k), wa(0.07 + 0.05 * k));
    }

    /// A field or track: flat and dark, with a thin outline.
    pub unsafe fn sunk(&self, b: R, rad: f32) {
        self.fill(b, rad, WELL);
        self.ring(b.grow(-0.5), rad - 0.5, wa(0.11), 1.0);
    }

    pub unsafe fn text(&self, t: &str, b: R, size: f32, bold: bool, al: Al, c: C) {
        let s: Vec<u16> = t.encode_utf16().collect();
        self.s.rt.DrawText(&s, &self.g.format(size, bold, al), &b.d2(), self.b(c), D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    }

    /// A glyph of the Windows symbol font: the real minimize, maximize and close signs.
    pub unsafe fn native_glyph(&self, ch: char, b: R, size: f32, c: C) {
        let key = (size * 10.0) as u32;
        let have = self.g.native.borrow().get(&key).cloned();
        let f = match have {
            Some(f) => f,
            None => {
                let Ok(f) = self.g.dw.CreateTextFormat(
                    w!("Segoe MDL2 Assets"),
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("en-us"),
                ) else {
                    return;
                };
                let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                self.g.native.borrow_mut().insert(key, f.clone());
                f
            }
        };
        let mut u = [0u16; 2];
        self.s.rt.DrawText(ch.encode_utf16(&mut u), &f, &b.d2(), self.b(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
    }

    /// A Tabler icon in the middle of `b`, alone, without text.
    pub unsafe fn icon(&self, path: &'static str, b: R, size: f32, c: C) {
        self.draw_icon(path, b, size, c, Icon::Line, 1.5);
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
        let Ok(bmp) = self.s.rt.CreateBitmap(
            D2D_SIZE_U { width: w as u32, height: h as u32 },
            Some(out.as_ptr() as *const _),
            w as u32 * 4,
            &D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                dpiX: 96.0,
                dpiY: 96.0,
            },
        ) else {
            return;
        };
        if let Ok(br) = self.s.rt.CreateBitmapBrush(&bmp, None, None) {
            let off = MORE as f32 * CELL;
            br.SetTransform(&Matrix3x2 { M11: CELL, M12: 0.0, M21: 0.0, M22: CELL, M31: b.x - off, M32: b.y - off });
            br.SetOpacity(self.s.alpha.get());
            self.s.rt.FillRoundedRectangle(&rr(b, rad), &br);
        }
    }

    /// Pixels with multiplied alpha that are new in each frame.
    pub unsafe fn pixels(&self, px: &[u8], w: usize, h: usize, b: R) {
        let p = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        assert!(px.len() >= w * h * 4);
        if let Ok(bmp) = self.s.rt.CreateBitmap(D2D_SIZE_U { width: w as u32, height: h as u32 }, Some(px.as_ptr() as *const _), w as u32 * 4, &p) {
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
                let p = D2D1_BITMAP_PROPERTIES {
                    pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                    dpiX: 96.0,
                    dpiY: 96.0,
                };
                let Ok(x) = self.s.rt.CreateBitmap(D2D_SIZE_U { width: img.w, height: img.h }, None, 0, &p) else { return false };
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

/// Make a shape from SVG path data.
unsafe fn svg_path(f: &ID2D1Factory, d: &str) -> Result<ID2D1PathGeometry> {
    let geo = f.CreatePathGeometry()?;
    let sink = geo.Open()?;
    let b = d.as_bytes();
    let mut i = 0;
    let (mut x, mut y, mut sx, mut sy) = (0f32, 0f32, 0f32, 0f32);
    let (mut cx, mut cy) = (0f32, 0f32); // last control point, for `s`
    let mut open = false;
    let mut cmd = b'M';
    let skip = |i: &mut usize| {
        while *i < b.len() && (b[*i].is_ascii_whitespace() || b[*i] == b',') {
            *i += 1;
        }
    };
    let num = |i: &mut usize| -> f32 {
        skip(i);
        let s = *i;
        let mut dot = false;
        while *i < b.len() {
            let c = b[*i];
            let ok = c.is_ascii_digit() || (c == b'-' && *i == s) || (c == b'.' && !dot);
            if !ok {
                break;
            }
            dot |= c == b'.';
            *i += 1;
        }
        d[s..*i].parse().unwrap_or(0.0)
    };
    loop {
        skip(&mut i);
        if i >= b.len() {
            break;
        }
        if b[i].is_ascii_alphabetic() {
            cmd = b[i];
            i += 1;
        } else if !(b[i].is_ascii_digit() || b[i] == b'-' || b[i] == b'.') {
            break;
        }
        let rel = cmd.is_ascii_lowercase();
        let (ox, oy) = if rel { (x, y) } else { (0.0, 0.0) };
        let up = cmd.to_ascii_uppercase();
        if up == b'M' {
            if open {
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
                open = false;
            }
            x = ox + num(&mut i);
            y = oy + num(&mut i);
            (sx, sy) = (x, y);
            cmd = if rel { b'l' } else { b'L' };
            continue;
        }
        if up == b'Z' {
            if open {
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                open = false;
            }
            (x, y) = (sx, sy);
            continue;
        }
        if !open {
            sink.BeginFigure(pt(x, y), D2D1_FIGURE_BEGIN_FILLED);
            open = true;
        }
        let mut control = None;
        match up {
            b'L' => {
                x = ox + num(&mut i);
                y = oy + num(&mut i);
                sink.AddLine(pt(x, y));
            }
            b'H' => {
                x = ox + num(&mut i);
                sink.AddLine(pt(x, y));
            }
            b'V' => {
                y = oy + num(&mut i);
                sink.AddLine(pt(x, y));
            }
            b'C' | b'S' => {
                let p1 = if up == b'C' { pt(ox + num(&mut i), oy + num(&mut i)) } else { pt(2.0 * x - cx, 2.0 * y - cy) };
                let p2 = pt(ox + num(&mut i), oy + num(&mut i));
                x = ox + num(&mut i);
                y = oy + num(&mut i);
                sink.AddBezier(&D2D1_BEZIER_SEGMENT { point1: p1, point2: p2, point3: pt(x, y) });
                control = Some((p2.x, p2.y));
            }
            b'A' => {
                let (rx, ry, rot) = (num(&mut i), num(&mut i), num(&mut i));
                let flag = |i: &mut usize| {
                    skip(i);
                    *i += 1;
                    b[*i - 1] == b'1'
                };
                let (large, sweep) = (flag(&mut i), flag(&mut i));
                x = ox + num(&mut i);
                y = oy + num(&mut i);
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: pt(x, y),
                    size: D2D_SIZE_F { width: rx, height: ry },
                    rotationAngle: rot,
                    sweepDirection: if sweep { D2D1_SWEEP_DIRECTION_CLOCKWISE } else { D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE },
                    arcSize: if large { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
                });
            }
            _ => break,
        }
        (cx, cy) = control.unwrap_or((x, y));
    }
    if open {
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
    }
    sink.Close()?;
    Ok(geo)
}
