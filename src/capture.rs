//! Screen capture with DXGI Desktop Duplication.
//! All frames stay on the GPU. A small shader (`shaders/convert.hlsl`) converts BGRA to NV12 and draws the
//! mouse pointer. The video processor of the driver does it only when a GPU cannot do it with the shader:
//! with a visible pointer it costs a game about four times more.

use crate::mirror::{self, Mirror};
use crate::only::{both, place_of, Area, Eye, Hidden, View, CALM};
use std::time::{Duration, Instant};
use windows::core::{Interface, Result};
use windows::Win32::Foundation::{HMODULE, RECT, S_FALSE, S_OK, TRUE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

/// A texture for pictures that the GPU draws and reads.
unsafe fn texture(d: &ID3D11Device, w: u32, h: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..Default::default()
    };
    let mut t = None;
    d.CreateTexture2D(&desc, None, Some(&mut t)).map(|_| t.unwrap())
}

/// The view of a texture. It is made one time, and it keeps the texture alive, so the key stays valid.
fn cached<T: Clone>(list: &mut Vec<(usize, T)>, max: usize, of: &ID3D11Texture2D, make: impl FnOnce() -> Result<T>) -> Result<T> {
    let key = of.as_raw() as usize;
    if let Some(v) = list.iter().find(|v| v.0 == key) {
        return Ok(v.1.clone());
    }
    let v = make()?;
    if list.len() < max {
        list.push((key, v.clone()));
    }
    Ok(v)
}

/// The shader conversion: two draws for the picture, two small ones for the pointer.
struct Shader {
    vs: [ID3D11VertexShader; 2],
    /// Brightness and colour, without and with the pointer.
    ps: [[ID3D11PixelShader; 2]; 2],
    samplers: [Option<ID3D11SamplerState>; 2],
    /// One set of values for each of the two planes.
    area: [ID3D11Buffer; 2],
    area_now: [[f32; 12]; 2],
    /// Draw only inside of a rectangle.
    inside: ID3D11RasterizerState,
    // Views are made one time for each texture and then used again.
    inputs: Vec<(usize, ID3D11ShaderResourceView)>,
    outputs: Vec<(usize, [ID3D11RenderTargetView; 2])>,
    pointer: Option<ID3D11ShaderResourceView>,
    difference: Option<(ID3D11PixelShader, ID3D11Query)>,
}

impl Shader {
    unsafe fn new(d: &ID3D11Device) -> Result<Shader> {
        let vs = |code: &[u8]| {
            let mut v = None;
            d.CreateVertexShader(code, None, Some(&mut v)).map(|_| v.unwrap())
        };
        let ps = |code: &[u8]| {
            let mut v = None;
            d.CreatePixelShader(code, None, Some(&mut v)).map(|_| v.unwrap())
        };
        let sampler = |mode: D3D11_TEXTURE_ADDRESS_MODE| {
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: mode,
                AddressV: mode,
                AddressW: mode,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut v = None;
            d.CreateSamplerState(&desc, Some(&mut v)).map(|_| v)
        };
        let buffer = || {
            let desc = D3D11_BUFFER_DESC { ByteWidth: 48, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
            let mut v = None;
            d.CreateBuffer(&desc, None, Some(&mut v)).map(|_| v.unwrap())
        };
        let inside = {
            let desc = D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: TRUE, ScissorEnable: TRUE, ..Default::default() };
            let mut v = None;
            d.CreateRasterizerState(&desc, Some(&mut v)).map(|_| v.unwrap())?
        };
        Ok(Shader {
            difference: None,
            inside,
            vs: [vs(include_bytes!("shaders/full.cso"))?, vs(include_bytes!("shaders/area.cso"))?],
            ps: [
                [ps(include_bytes!("shaders/y_full.cso"))?, ps(include_bytes!("shaders/uv_full.cso"))?],
                [ps(include_bytes!("shaders/y_area.cso"))?, ps(include_bytes!("shaders/uv_area.cso"))?],
            ],
            samplers: [sampler(D3D11_TEXTURE_ADDRESS_CLAMP)?, sampler(D3D11_TEXTURE_ADDRESS_BORDER)?],
            area: [buffer()?, buffer()?],
            area_now: [[f32::NAN; 12]; 2],
            inputs: Vec::new(),
            outputs: Vec::new(),
            pointer: None,
        })
    }

    unsafe fn input(&mut self, d: &ID3D11Device, t: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView> {
        cached(&mut self.inputs, 8, t, || {
            let mut v = None;
            d.CreateShaderResourceView(t, None, Some(&mut v)).map(|_| v.unwrap())
        })
    }

    // The encoder uses the same context, so set everything each time.
    unsafe fn start(ctx: &ID3D11DeviceContext) {
        ctx.IASetInputLayout(None);
        ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
        ctx.RSSetState(None);
        ctx.OMSetBlendState(None, None, u32::MAX);
        ctx.OMSetDepthStencilState(None, 0);
    }

    /// Count the pixels that differ. There is no output picture and no copy to the CPU.
    unsafe fn same(&mut self, d: &ID3D11Device, ctx: &ID3D11DeviceContext, a: &ID3D11Texture2D, b: &ID3D11Texture2D, size: (i32, i32), fps: u32) -> Result<bool> {
        if self.difference.is_none() {
            let (mut ps, mut q) = (None, None);
            d.CreatePixelShader(include_bytes!("shaders/different.cso"), None, Some(&mut ps))?;
            d.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_OCCLUSION, MiscFlags: 0 }, Some(&mut q))?;
            self.difference = Some((ps.unwrap(), q.unwrap()));
        }
        let inputs = [Some(self.input(d, a)?), Some(self.input(d, b)?)];
        let (ps, q) = self.difference.as_ref().unwrap();
        Shader::start(ctx);
        ctx.OMSetRenderTargets(None, None);
        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: size.0 as f32, Height: size.1 as f32, MaxDepth: 1.0, ..Default::default() }]));
        ctx.VSSetShader(&self.vs[0], None);
        ctx.PSSetShader(ps, None);
        ctx.PSSetShaderResources(0, Some(&inputs));
        ctx.Begin(q);
        ctx.Draw(3, 0);
        ctx.End(q);
        ctx.PSSetShaderResources(0, Some(&[None, None]));
        ctx.Flush();
        // Never skip a picture on a late answer. GetData in the crate treats S_FALSE as success.
        let start = Instant::now();
        let mut pixels = u64::MAX;
        loop {
            std::thread::sleep(Duration::from_micros(500));
            let code = (ctx.vtable().GetData)(ctx.as_raw(), q.as_raw(), &mut pixels as *mut _ as _, 8, D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32);
            if code != S_FALSE || start.elapsed().as_micros() > 333_333 / fps as u128 {
                return Ok(code == S_OK && pixels == 0);
            }
        }
    }
}

/// The screen with this name at one graphics card. An empty name is the first one.
unsafe fn screen_of(card: &IDXGIAdapter, name: &str) -> Option<IDXGIOutput> {
    (0..).map_while(|i| card.EnumOutputs(i).ok()).find(|o| {
        name.is_empty() || o.GetDesc().map_or(false, |d| String::from_utf16_lossy(&d.DeviceName).trim_end_matches('\0') == name)
    })
}

/// Look for a screen at all graphics cards: the number of the card, the card and the screen.
unsafe fn find(name: &str) -> Option<(u32, IDXGIAdapter, IDXGIOutput)> {
    if name.is_empty() {
        return None;
    }
    let f: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
    (0..).map_while(|i| f.EnumAdapters(i).ok().map(|a| (i, a))).find_map(|(i, a)| screen_of(&a, name).map(|o| (i, a, o)))
}

unsafe fn luid(card: &IDXGIAdapter) -> Option<(u32, i32)> {
    card.GetDesc().ok().map(|d| (d.AdapterLuid.LowPart, d.AdapterLuid.HighPart))
}

/// The largest place with the shape of `src` in the middle of `out`. A difference of some pixels is no other shape.
fn fit(src: (u64, u64), out: (u32, u32)) -> (u32, u32, u32, u32) {
    let (w, h) = (src.0 * out.1 as u64, src.1 * out.0 as u64);
    if w.abs_diff(h) * 100 < w.max(h) {
        return (0, 0, out.0, out.1);
    }
    // Wider than the picture: bars above and below.
    let size = if w > h { (out.0, (h / src.0) as u32 & !1) } else { ((w / src.1) as u32 & !1, out.1) };
    ((out.0 - size.0) / 2 & !1, (out.1 - size.1) / 2 & !1, size.0.max(2), size.1.max(2))
}

/// The screen has the size `now` and was made for `native`: does it stretch the picture along its long side, as with
/// 4:3 on a 16:9 screen? Then the size that it was made for, turned as the user sees it.
fn stretched(now: (u32, u32), native: (u32, u32)) -> Option<(u32, u32)> {
    let long = |s: (u32, u32)| s.0.max(s.1) as u64;
    let short = |s: (u32, u32)| s.0.min(s.1) as u64;
    // A difference of some pixels is no other shape.
    let other = long(native) * short(now) * 100 > long(now) * short(native) * 101;
    other.then(|| if now.0 < now.1 { (short(native) as u32, long(native) as u32) } else { (long(native) as u32, short(native) as u32) })
}

/// A part of a turned screen (`w` x `h`, as the user sees it) in the image of the panel.
fn part_to_panel(p: Area, w: i32, h: i32, turn: u32) -> Area {
    match turn {
        1 => [p[1], w - p[2], p[3], w - p[0]],
        2 => [w - p[2], h - p[3], w - p[0], h - p[1]],
        3 => [h - p[3], p[0], h - p[1], p[2]],
        _ => p,
    }
}

/// The picture of a turned screen (`w` x `h`, as the user sees it) in the order of the panel. None = not turned.
fn to_panel(px: &[u32], w: usize, h: usize, turn: u32) -> Option<Vec<u32>> {
    let (pw, ph) = if turn % 2 == 1 { (h, w) } else { (w, h) };
    let from = |x: usize, y: usize| match turn {
        1 => (w - 1 - y, x),
        2 => (w - 1 - x, h - 1 - y),
        _ => (y, h - 1 - x),
    };
    (turn > 0).then(|| (0..pw * ph).map(|i| from(i % pw, i / pw)).map(|(x, y)| px[y * w + x]).collect())
}

/// A pointer pixel that inverts the screen: white without alpha. Other pixels without alpha are `[0; 4]`.
const INVERT: [u8; 4] = [255, 255, 255, 0];

/// The pointer shape of Windows as BGRA with alpha, or `INVERT`. `h` is the height of the picture.
fn pointer_pixels(buf: &[u8], w: usize, h: usize, pitch: usize, mono: bool, masked: bool, px: &mut Vec<[u8; 4]>) {
    px.clear();
    px.reserve(w * h);
    for y in 0..h {
        for x in 0..w {
            px.push(if mono {
                let bit = 0x80u8 >> (x % 8);
                let and = buf[y * pitch + x / 8] & bit != 0;
                let xor = buf[(y + h) * pitch + x / 8] & bit != 0;
                match (and, xor) {
                    (false, false) => [0, 0, 0, 255],
                    (false, true) => [255, 255, 255, 255],
                    (true, false) => [0; 4],
                    (true, true) => INVERT,
                }
            } else {
                let i = y * pitch + x * 4;
                let (b, g, r, a) = (buf[i], buf[i + 1], buf[i + 2], buf[i + 3]);
                match (masked, a) {
                    (false, 0) => [0; 4],
                    (false, _) => [b, g, r, a],
                    (true, 0) => [b, g, r, 255],
                    (true, _) if b | g | r == 0 => [0; 4],
                    (true, _) => INVERT,
                }
            });
        }
    }
}

/// A number from 0 to 2 as a 16 bit float.
fn half(v: f32) -> u16 {
    if v < 6.2e-5 { 0 } else { ((v.to_bits() + 0x1000 >> 13) - (112 << 10)) as u16 }
}

/// Windows needs up to one screen picture for the next image after a release, and this time in addition.
const HOLD_SPARE_MS: f64 = 1.8;

pub struct Capture {
    pub device: ID3D11Device,
    context: ID3D11DeviceContext,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    dupl: Option<IDXGIOutputDuplication>,
    /// Our copy of the newest desktop image. Only made in copy mode.
    held: Option<ID3D11Texture2D>,
    held_view: Option<ID3D11VideoProcessorInputView>,
    /// Direct mode: `convert` reads the desktop image of Windows, without a copy.
    /// The recorder then must call `convert` in each pass where `grab` returned true, and only then.
    pub direct: bool,
    /// We have the desktop image of Windows in our hands (until the next `grab`).
    frame_held: bool,
    desk: Option<ID3D11Texture2D>,
    /// The next image is new for the recorder (first image, or first after a capture loss).
    fresh: bool,
    /// Where the captured monitor is on the Windows desktop.
    desk_x: i32,
    desk_y: i32,
    /// How many times the screenshot gave the first image.
    pub shots: u32,
    // Views are made one time for each texture and then used again.
    in_views: Vec<(usize, ID3D11VideoProcessorInputView)>,
    out_views: Vec<(usize, ID3D11VideoProcessorOutputView)>,
    /// None: this GPU uses the video processor.
    shader: Option<Shader>,
    /// Hold the image of Windows after the conversion (see `holds`).
    keep: bool,
    /// For how many frames in a row the screen changed fast enough for that.
    fast: u32,
    /// The time from one screen picture to the next, in ms.
    refresh_ms: f64,
    vp_enum: Option<ID3D11VideoProcessorEnumerator>,
    vp: Option<ID3D11VideoProcessor>,
    /// The name of the screen that Windows uses, for example `\\\\.\\DISPLAY2`. Empty = the main screen.
    pub target: String,
    /// The wanted screen is at another graphics card. This needs a new device and encoder.
    pub elsewhere: bool,
    /// How the screen is turned: 0, or 1 to 3 for 90, 180 and 270 degrees.
    turn: u32,
    /// The size of the screen as the user sees it.
    pub src_w: u32,
    pub src_h: u32,
    pub hz: f64,
    pub out_w: u32,
    pub out_h: u32,
    /// Fill the clip with the picture of a 4:3 screen mode, as the screen does. Else it gets black bars.
    stretch: bool,
    /// The size of the screen now, and the one that it was made for. None: both have the same shape.
    wide: Option<[(u32, u32); 2]>,
    /// The screen that `wide` is about, and its size.
    sized: (String, (u32, u32)),
    fps: u32,
    retry_at: std::time::Instant,
    pub lost_count: u32,
    /// How many pictures the video processor can mix. The pointer needs 2.
    pub max_streams: u32,
    pub feature_caps: u32,
    // The mouse pointer: a small picture that the video processor puts on top.
    cur_tex: Option<ID3D11Texture2D>,
    cur_view: Option<ID3D11VideoProcessorInputView>,
    cur_w: i32,
    cur_h: i32,
    cur_x: i32,
    cur_y: i32,
    cur_visible: bool,
    shape_buf: Vec<u8>,
    pixels: Vec<[u8; 4]>,
    /// Record only this window (0 = no game runs now). None: the whole screen. See only.rs.
    only: Option<isize>,
    eye: Eye,
    /// The part of the screen that the picture shows. None: all of it.
    view: Option<View>,
    /// Why the game is not visible now. Then the last picture of it stays.
    pub hidden: Option<Hidden>,
    /// The picture of the game window alone (see mirror.rs). When that does not work, the screen is recorded and cut.
    mirror: Option<Mirror>,
    /// Small encoded pictures in a row, and whether the last picture was an exact repeat.
    pub small: u32,
    pub repeat: bool,
    /// The pictures come from there now, and the screen duplication is closed.
    mirrored: bool,
    /// Only the screen until this time.
    screen_until: Option<Instant>,
    faults: u32,
    /// The game has the screen for itself, and when that was looked at.
    exclusive: (bool, Option<Instant>),
    /// The game window, its size, and since when.
    shown: (isize, (i32, i32), Instant),
    /// How many of `FIT_AGAIN` are done.
    fits: usize,
    /// How often a start with this device failed, see `SPARE`.
    tries: u32,
    /// The game and the size in the last line of the log.
    told: (isize, (i32, i32)),
    /// The mouse pointer that `cur_tex` shows, and its hot spot.
    cursor: (isize, (i32, i32)),
}

/// The device of a start that failed because there was no screen or no encoder, its screen, and how often it failed.
static SPARE: std::sync::Mutex<Option<(ID3D11Device, String, u32)>> = std::sync::Mutex::new(None);

/// False after a reset of the graphics driver, and when a card or a screen is new or gone.
unsafe fn still_good(d: &ID3D11Device) -> bool {
    let list = || d.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent::<IDXGIFactory1>();
    d.GetDeviceRemovedReason().is_ok() && list().is_ok_and(|f| f.IsCurrent().as_bool())
}

/// After a fault of the mirror, record the screen for this many seconds. Each more fault makes it four times longer.
const NO_MIRROR: u64 = 30;

/// When a window gets or loses its title bar, Windows can fit the game with the old frame for a moment (seen: 1 % too
/// small, until the next change). So it does it again, this many ms after the last change.
const FIT_AGAIN: [u64; 4] = [100, 400, 1000, 3000];

impl Capture {
    /// `height` is the output height. 0 = the height of the screen.
    /// `target` is the name of the screen, see there.
    pub fn new(fps: u32, height: u32, use_shader: bool, stretch: bool, target: &str) -> Result<Self> {
        unsafe {
            // A new device makes the graphics card run at its highest clock for 3 seconds. The recorder tries again every
            // 2 seconds while there is no screen, so it takes the same device again.
            let (mut device, mut tries) = (None, 0);
            if let Some((d, of, n)) = SPARE.lock().unwrap().take() {
                if of == target && n < 150 && still_good(&d) {
                    (device, tries) = (Some(d), n);
                }
            }
            if device.is_none() {
                // The first graphics card has the main screen. Only another card must be named.
                let card = find(target).filter(|f| f.0 > 0).map(|f| f.1);
                D3D11CreateDevice(
                    card.as_ref(),
                    if card.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE },
                    HMODULE::default(),
                    // No extra worker threads in Direct3D: OpenClip draws nothing, so they are idle.
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT
                        | D3D11_CREATE_DEVICE_VIDEO_SUPPORT
                        | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
                    Some(&[D3D_FEATURE_LEVEL_11_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    None,
                )?;
            }
            let device = device.unwrap();
        crate::stamp("Direct3D device made");
            let context = device.GetImmediateContext()?;
            // The encoder uses the device from its own threads.
            let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(TRUE);
            let vdev: ID3D11VideoDevice = device.cast()?;
            let vctx: ID3D11VideoContext = context.cast()?;
            let shader = if use_shader { Shader::new(&device).ok() } else { None };
            let mut c = Capture {
                shader,
                keep: false,
                fast: 0,
                refresh_ms: 0.0,
                device,
                context,
                vdev,
                vctx,
                dupl: None,
                held: None,
                held_view: None,
                direct: false,
                frame_held: false,
                desk: None,
                fresh: true,
                desk_x: 0,
                desk_y: 0,
                shots: 0,
                in_views: Vec::new(),
                out_views: Vec::new(),
                vp_enum: None,
                vp: None,
                target: target.into(),
                elsewhere: false,
                turn: 0,
                src_w: 0,
                src_h: 0,
                hz: 0.0,
                out_w: 0,
                out_h: 0,
                stretch,
                wide: None,
                sized: (String::new(), (0, 0)),
                fps,
                retry_at: std::time::Instant::now(),
                lost_count: 0,
                max_streams: 1,
                feature_caps: 0,
                cur_tex: None,
                cur_view: None,
                cur_w: 0,
                cur_h: 0,
                cur_x: 0,
                cur_y: 0,
                cur_visible: false,
                shape_buf: Vec::new(),
                pixels: Vec::new(),
                only: None,
                eye: Eye::default(),
                view: None,
                hidden: None,
                mirror: None,
                small: 0,
                repeat: false,
                mirrored: false,
                screen_until: None,
                faults: 0,
                exclusive: (false, None),
                shown: (0, (0, 0), Instant::now()),
                fits: 0,
                tries,
                told: (0, (0, 0)),
                cursor: (0, (0, 0)),
            };
            if let Err(e) = c.open() {
                if !c.elsewhere {
                    *SPARE.lock().unwrap() = Some((c.device.clone(), target.into(), tries + 1));
                }
                return Err(e);
            }
        crate::stamp("screen duplication open");
            // The output size stays the same for the life of the encoder.
            let (w, h) = c.wide.map_or((c.src_w, c.src_h), |s| s[1]);
            (c.out_w, c.out_h) = out_size(w, h, height);
            c.prepare()?;
            Ok(c)
        }
    }

    /// The encoder did not start. The next try takes the same device, with the same `target` as in `new`.
    /// The fault can also be in the device, so there is a new one after 10 tries, that is each 20 s.
    pub fn keep_device(&self, target: &str) {
        *SPARE.lock().unwrap() = Some((self.device.clone(), target.into(), self.tries + 15));
    }

    /// From now on record this screen. The size of the picture stays: a screen with another shape gets black bars.
    pub fn aim(&mut self, target: &str) {
        if self.mirrored {
            // The game window counts, and not the screen.
            self.target = target.into();
        } else if self.target != target {
            self.release();
            self.target = target.into();
            self.cur_visible = false;
            self.dupl = None;
            self.retry_at = std::time::Instant::now();
        }
    }

    /// Record only this window, 0 = none. The first call must come before the first `grab`.
    pub fn only(&mut self, window: isize) {
        if self.only.is_none() {
            self.hidden = Some(Hidden::Away);
        }
        self.only = Some(window);
    }

    /// Where is the game now? True: the picture shows another part of the screen than before.
    unsafe fn look(&mut self) -> bool {
        let Some(game) = self.only else { return false };
        let screen = [self.desk_x, self.desk_y, self.desk_x + self.src_w as i32, self.desk_y + self.src_h as i32];
        let v = match self.eye.look(game, screen) {
            // Only the shader can paint a part black.
            Ok(v) if self.shader.is_none() && !v.covers.is_empty() => Err(Hidden::Covered(0)),
            v => v,
        };
        match v {
            Ok(v) => {
                // The image that we have is from before the game was hidden.
                let back = self.hidden.take().is_some();
                self.fresh |= back;
                let new = back || self.view.as_ref() != Some(&v);
                self.view = Some(v);
                new
            }
            Err(e) => {
                self.hidden = Some(e);
                false
            }
        }
    }

    /// The size of the screen, or of the game when only that is recorded.
    pub fn source(&self) -> (u32, u32) {
        let c = self.crop();
        ((c[2] - c[0]) as u32, (c[3] - c[1]) as u32)
    }

    /// The part of the screen in the picture.
    fn crop(&self) -> Area {
        self.view.as_ref().map_or([0, 0, self.src_w as i32, self.src_h as i32], |v| v.crop)
    }

    /// Start (or start again) the duplication of the screen.
    unsafe fn open(&mut self) -> Result<()> {
        self.dupl = None;
        self.elsewhere = false;
        let adapter = self.device.cast::<IDXGIDevice>()?.GetAdapter()?;
        let output = match screen_of(&adapter, &self.target) {
            Some(o) => o,
            // A screen that is new since the start, a screen of another card, or it is gone.
            None => match find(&self.target) {
                Some((_, card, o)) if luid(&card) == luid(&adapter) => o,
                Some(_) => {
                    self.elsewhere = true;
                    return Err(DXGI_ERROR_NOT_FOUND.into());
                }
                None => adapter.EnumOutputs(0)?,
            },
        };
        let output: IDXGIOutput1 = output.cast()?;
        let dupl = output.DuplicateOutput(&self.device)?;
        let od = output.GetDesc()?;
        let place = od.DesktopCoordinates;
        self.desk_x = place.left;
        self.desk_y = place.top;
        self.turn = (od.Rotation.0 - 1).clamp(0, 3) as u32;
        let (w, h) = ((place.right - place.left) as u32, (place.bottom - place.top) as u32);
        let name = String::from_utf16_lossy(&od.DeviceName);
        self.measure(name.trim_end_matches('\0').into(), (w, h));
        let rate = dupl.GetDesc().ModeDesc.RefreshRate;
        self.refresh_ms = if rate.Numerator > 0 { rate.Denominator as f64 * 1000.0 / rate.Numerator as f64 } else { 1000.0 };
        self.hz = 1000.0 / self.refresh_ms;
        self.frame_held = false;
        self.desk = None;
        self.fresh = true;
        self.in_views.clear();
        if let Some(sh) = self.shader.as_mut() {
            sh.inputs.clear();
        }
        // The copy can have another size, and it shows the old screen.
        self.held = None;
        self.held_view = None;
        if w != self.src_w || h != self.src_h {
            self.src_w = w;
            self.src_h = h;
            if self.out_w != 0 {
                self.prepare()?;
            }
        }
        self.dupl = Some(dupl);
        Ok(())
    }

    /// The screen of the pictures has this name and size now. Does it stretch them?
    fn measure(&mut self, name: String, now: (u32, u32)) {
        let wide = if self.stretch { crate::screens::native(&name).and_then(|n| stretched(now, n)).map(|n| [now, n]) } else { None };
        if wide != self.wide {
            crate::log::note(match wide {
                Some([a, b]) => format!("Stretches the picture as the screen does: {} x {} on a screen of {} x {}", a.0, a.1, b.0, b.1),
                None => "Does not stretch the picture: the screen has its own shape".into(),
            });
        }
        (self.wide, self.sized) = (wide, (name, now));
    }

    /// The size of the image that Windows gives: as the panel shows it, not turned.
    fn panel(&self) -> (u32, u32) {
        if self.turn % 2 == 1 { (self.src_h, self.src_w) } else { (self.src_w, self.src_h) }
    }

    /// Where the screen is in the picture: left, top, width, height. All are even.
    fn fit(&self) -> (u32, u32, u32, u32) {
        let c = self.crop();
        let [now, native] = self.wide.unwrap_or([(1, 1); 2]).map(|s| (s.0 as u64, s.1 as u64));
        fit(((c[2] - c[0]) as u64 * native.0 * now.1, (c[3] - c[1]) as u64 * native.1 * now.0), (self.out_w, self.out_h))
    }

    unsafe fn prepare(&mut self) -> Result<()> {
        if self.shader.is_some() {
            // The shader can always draw the pointer.
            self.max_streams = 2;
            return Ok(());
        }
        self.make_processor()
    }

    unsafe fn make_processor(&mut self) -> Result<()> {
        let rate = DXGI_RATIONAL { Numerator: self.fps, Denominator: 1 };
        let cd = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: self.panel().0,
            InputHeight: self.panel().1,
            OutputFrameRate: rate,
            OutputWidth: self.out_w,
            OutputHeight: self.out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let en = self.vdev.CreateVideoProcessorEnumerator(&cd)?;
        let vp = self.vdev.CreateVideoProcessor(&en, 0)?;
        // Input: RGB, full range. Output: YCbCr BT.709, limited range (16-235).
        let cs_in = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        let cs_out = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
        self.vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &cs_in);
        self.vctx.VideoProcessorSetOutputColorSpace(&vp, &cs_out);
        self.vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        // Black bars, with the same black as in the picture.
        let black = D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { YCbCr: D3D11_VIDEO_COLOR_YCbCrA { Y: 16.0 / 255.0, Cb: 128.0 / 255.0, Cr: 128.0 / 255.0, A: 1.0 } } };
        self.vctx.VideoProcessorSetOutputBackgroundColor(&vp, true, &black);
        // No driver "image enhancement".
        self.vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
        self.held_view = None;
        self.in_views.clear();
        self.out_views.clear();
        let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
        en.GetVideoProcessorCaps(&mut caps)?;
        self.max_streams = caps.MaxInputStreams;
        if self.max_streams >= 2 {
            self.vctx.VideoProcessorSetStreamColorSpace(&vp, 1, &cs_in);
            self.vctx.VideoProcessorSetStreamFrameFormat(&vp, 1, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            self.vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 1, false);
            // Use the alpha values of the pointer picture.
            self.vctx.VideoProcessorSetStreamAlpha(&vp, 1, true, 1.0);
        }
        self.feature_caps = caps.FeatureCaps;
        self.vp_enum = Some(en);
        self.vp = Some(vp);
        self.cur_view = None;
        if self.cur_tex.is_some() {
            self.make_cursor_view()?;
        }
        Ok(())
    }

    unsafe fn make_cursor_view(&mut self) -> Result<()> {
        if let Some(sh) = self.shader.as_mut() {
            sh.pointer = None;
            return self.device.CreateShaderResourceView(self.cur_tex.as_ref().unwrap(), None, Some(&mut sh.pointer));
        }
        self.cur_view = Some(self.input_view(self.cur_tex.as_ref().unwrap())?);
        Ok(())
    }

    /// Read the new pointer picture and convert it to BGRA with alpha.
    unsafe fn update_shape(&mut self, dupl: &IDXGIOutputDuplication, size: u32) -> Result<()> {
        self.shape_buf.resize(size as usize, 0);
        let mut need = 0;
        let mut si = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        dupl.GetFramePointerShape(size, self.shape_buf.as_mut_ptr() as *mut _, &mut need, &mut si)?;
        let buf = &self.shape_buf;
        let w = si.Width as usize;
        let pitch = si.Pitch as usize;
        let mono = si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        let masked = si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32;
        let h = if mono { si.Height as usize / 2 } else { si.Height as usize };
        if w == 0 || h == 0 {
            return Ok(());
        }
        pointer_pixels(buf, w, h, pitch, mono, masked, &mut self.pixels);
        self.upload_pointer(w as i32, h as i32)
    }

    /// Give the pointer picture in `pixels` to the GPU.
    unsafe fn upload_pointer(&mut self, w: i32, h: i32) -> Result<()> {
        let float = self.shader.is_some();
        if self.cur_tex.is_none() || self.cur_w != w || self.cur_h != h {
            let format = if float { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM };
            self.cur_tex = Some(texture(&self.device, w as u32, h as u32, format)?);
            self.cur_w = w;
            self.cur_h = h;
            self.make_cursor_view()?;
        }
        let t = self.cur_tex.as_ref().unwrap();
        if float {
            // The shader calculates `screen * (1 - alpha) + colour`, with a colour that is already multiplied with
            // the alpha. So alpha 2 and white give `1 - screen`: the inverted screen. This also stays right between
            // two pixels, for a smaller picture.
            let px: Vec<[u16; 4]> = self
                .pixels
                .iter()
                .map(|p| match *p {
                    INVERT => [1.0, 1.0, 1.0, 2.0].map(half),
                    [b, g, r, a] => {
                        let a = a as f32 / 255.0;
                        [r as f32 / 255.0 * a, g as f32 / 255.0 * a, b as f32 / 255.0 * a, a].map(half)
                    }
                })
                .collect();
            self.context.UpdateSubresource(t, 0, None, px.as_ptr() as *const _, (w * 8) as u32, 0);
        } else {
            // The video processor cannot invert. Grey is visible on light and dark.
            let px: Vec<[u8; 4]> = self.pixels.iter().map(|p| if *p == INVERT { [128, 128, 128, 255] } else { *p }).collect();
            self.context.UpdateSubresource(t, 0, None, px.as_ptr() as *const _, (w * 4) as u32, 0);
        }
        Ok(())
    }

    pub fn method(&self) -> String {
        match self.shader {
            Some(_) => "shader".into(),
            None => format!("video processor, streams: {}, caps {:#x}", self.max_streams, self.feature_caps),
        }
    }

    /// Measurement only: stop the screen duplication.
    pub fn close(&mut self) {
        self.dupl = None;
        self.retry_at = std::time::Instant::now() + std::time::Duration::from_secs(100_000);
    }

    /// Copy the screen into our copy texture with the old Windows method (GDI). Used one time, for the first image.
    unsafe fn screenshot(&mut self) -> Result<()> {
        use windows::Win32::Graphics::Gdi::*;
        self.ensure_held()?;
        let (w, h) = (self.src_w as i32, self.src_h as i32);
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(screen);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top row first
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let r = match CreateDIBSection(mem, &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bmp) => {
                let old = SelectObject(mem, bmp);
                let r = BitBlt(mem, 0, 0, w, h, screen, self.desk_x, self.desk_y, SRCCOPY);
                if r.is_ok() && !bits.is_null() {
                    let px = std::slice::from_raw_parts(bits as *const u32, (w * h) as usize);
                    let (pw, _) = self.panel();
                    let turned = to_panel(px, w as usize, h as usize, self.turn);
                    let from = turned.as_ref().map_or(px.as_ptr(), |t| t.as_ptr());
                    self.context.UpdateSubresource(self.held.as_ref().unwrap(), 0, None, from as *const _, pw * 4, 0);
                }
                SelectObject(mem, old);
                let _ = DeleteObject(bmp);
                r
            }
            Err(e) => Err(e),
        };
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        r
    }

    /// Make our own copy texture (copy mode, and the fallback of direct mode).
    unsafe fn ensure_held(&mut self) -> Result<()> {
        if self.held.is_none() {
            let (w, h) = self.panel();
            self.held = Some(texture(&self.device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM)?);
            self.held_view = None;
            if self.only.is_some() {
                // The picture is black until the game is visible. A new texture can contain anything.
                let mut v = None;
                self.device.CreateRenderTargetView(self.held.as_ref().unwrap(), None, Some(&mut v))?;
                self.context.ClearRenderTargetView(&v.unwrap(), &[0.0, 0.0, 0.0, 1.0]);
            }
        }
        if self.shader.is_none() && self.held_view.is_none() {
            self.held_view = Some(self.input_view(self.held.as_ref().unwrap())?);
        }
        Ok(())
    }

    unsafe fn input_view(&self, tex: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        let vd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
        };
        let mut view = None;
        self.vdev.CreateVideoProcessorInputView(tex, self.vp_enum.as_ref().unwrap(), &vd, Some(&mut view))?;
        Ok(view.unwrap())
    }

    /// While we hold the desktop image, Windows does not copy each new screen picture for us. A screen with 240 Hz
    /// makes four of them for one of ours. After the release, Windows gives what came in the meantime
    /// at the next screen picture (measured: at most 4.2 ms at 240 Hz). So the release must come some time
    /// before the next frame: this function gives that time in ms. None: there is no image to give back.
    pub fn holds(&self) -> Option<f64> {
        (self.frame_held && self.keep).then_some(self.refresh_ms + HOLD_SPARE_MS)
    }

    /// Give the desktop image back to Windows.
    pub fn release(&mut self) {
        if std::mem::take(&mut self.frame_held) {
            if let Some(d) = self.dupl.as_ref() {
                let _ = unsafe { d.ReleaseFrame() };
            }
        }
    }

    /// The screen is gone: lock screen, administrator prompt, new screen mode or a driver reset.
    pub fn is_lost(&self) -> bool {
        self.dupl.is_none() && !self.mirrored
    }

    /// The newest picture of the game window alone. None: record the screen.
    unsafe fn grab_mirror(&mut self, game: isize, wait_ms: u32) -> Option<bool> {
        self.repeat = false;
        let now = Instant::now();
        if self.exclusive.1.map_or(true, |t| now - t > Duration::from_millis(500)) {
            self.exclusive = (game != 0 && mirror::exclusive(game), Some(now));
            // Also when the game ended.
            if self.mirror.as_ref().is_some_and(|m| !m.alive()) {
                self.mirror = None;
            }
            if self.stretch && self.mirrored && game != 0 {
                let (name, size) = crate::screens::size_at(game);
                if (&name, size) != (&self.sized.0, self.sized.1) {
                    self.measure(name, size);
                }
            }
        }
        if self.exclusive.0 || self.screen_until.is_some_and(|t| now < t) {
            if self.mirrored {
                crate::log::note("Records the screen and cuts out the game");
                self.told = (0, (0, 0));
                (self.mirrored, self.hidden) = (false, Some(Hidden::Away));
                self.view = None;
                self.retry_at = now;
                if let Some(m) = self.mirror.as_mut() {
                    m.rest();
                }
            }
            if let Some(m) = self.mirror.as_mut() {
                m.live();
            }
            return None;
        }
        if !self.mirrored {
            self.release();
            (self.mirrored, self.dupl, self.keep, self.view) = (true, None, false, None);
            (self.cur_visible, self.cursor.0) = (false, 0);
        }
        // Before there is a game: Windows needs some time for the start.
        if self.mirror.is_none() {
            match Mirror::new(&self.device, (self.src_w as i32, self.src_h as i32)) {
                Ok(m) => self.mirror = Some(m),
                Err(e) => return self.no_mirror(e.to_string()),
            }
        }
        let m = self.mirror.as_mut().unwrap();
        m.live();
        let place = if game == 0 { None } else { place_of(windows::Win32::Foundation::HWND(game as *mut _)) };
        let size = place.map_or((0, 0), |p| (p[2] - p[0], p[3] - p[1]));
        // No game, or its start window.
        let Some(place) = place.filter(|_| size.0 >= 200 && size.1 >= 150) else {
            self.hidden = Some(Hidden::Away);
            std::thread::sleep(Duration::from_millis(wait_ms.min(50) as u64));
            return Some(false);
        };
        let new_size = (game, size) != (self.shown.0, self.shown.1);
        if new_size {
            (self.shown, self.fits) = ((game, size, now), 0);
        }
        if (m.game, m.size) != (game, size) {
            // A new window gets a moment to open. After that, a new size counts at once, but while the user pulls at the
            // edge of the window there is a new one all the time.
            let from = if m.game == game { m.since } else { self.shown.2 };
            if now - from >= CALM {
                self.hidden = Some(Hidden::Moves);
                if let Err(e) = m.aim(game, size) {
                    return self.no_mirror(e.to_string());
                }
            } else if m.game != game || !mirror::alike(m.size, size) {
                self.hidden = Some(Hidden::Moves);
                std::thread::sleep(Duration::from_millis(wait_ms.min(50) as u64));
                return Some(false);
            } else if new_size {
                let _ = m.fit();
            }
        }
        if FIT_AGAIN.get(self.fits).is_some_and(|&ms| now - self.shown.2 >= Duration::from_millis(ms)) {
            self.fits += 1;
            let _ = m.fit();
        }
        if self.hidden == Some(Hidden::Away) {
            self.hidden = Some(Hidden::Moves);
            m.back();
        }
        // The size of the pictures. For a moment it can be another one than the size of the game.
        let size = m.size;
        // Windows also gives pictures while the game stands still. Only try the comparison
        // after half a second of small frames. Their size alone never decides to skip one.
        let mut check = |t: &ID3D11Texture2D| {
            if self.direct && self.hidden.is_none() && self.small >= self.fps / 2 {
                if let (Some(sh), Some(last)) = (&mut self.shader, &self.desk) {
                    self.repeat = sh.same(&self.device, &self.context, last, t, size, self.fps).unwrap_or(false);
                }
                if !self.repeat {
                    self.small = 0;
                }
            }
        };
        let mut new = m.take(&mut check);
        while new.is_none() && now.elapsed().as_millis() < wait_ms as u128 {
            std::thread::sleep(Duration::from_millis(4));
            new = m.take(&mut check);
        }
        if !m.works {
            if m.since.elapsed() > Duration::from_secs(4) {
                return self.no_mirror("no picture in 4 s".into());
            }
            return Some(false);
        }
        let mut changed = new.is_some() && !self.repeat;
        if let Some(t) = new {
            if self.hidden == Some(Hidden::Moves) {
                self.faults = 0;
                // From now on the "screen" is the picture of the mirror, with the game in it.
                let room = m.room;
                let part = View { crop: [0, 0, size.0, size.1], covers: Vec::new() };
                self.view = (room != size).then_some(part);
                (self.turn, self.held, self.held_view) = (0, None, None);
                self.in_views.clear();
                if let Some(sh) = self.shader.as_mut() {
                    sh.inputs.clear();
                }
                if (self.src_w, self.src_h) != (room.0 as u32, room.1 as u32) {
                    (self.src_w, self.src_h) = (room.0 as u32, room.1 as u32);
                    if let Err(e) = self.prepare() {
                        return self.no_mirror(e.to_string());
                    }
                }
            }
            self.hidden = None;
            self.desk = Some(t);
        }
        if self.told != (game, size) && self.hidden.is_none() && now - self.shown.2 >= CALM {
            self.told = (game, size);
            crate::log::note(format!("Records the window of the game alone, {} x {}", size.0, size.1));
        }
        if self.hidden.is_none() && self.max_streams >= 2 && self.look_at_pointer(game, place) {
            self.small = 0;
            changed = true;
        }
        Some(changed)
    }

    fn no_mirror(&mut self, why: String) -> Option<bool> {
        crate::log::note(format!("The window of the game cannot be recorded alone: {why}"));
        self.screen_until = Some(Instant::now() + Duration::from_secs(NO_MIRROR * 4u64.pow(self.faults.min(4))));
        self.faults += 1;
        self.mirror = None;
        // The next call opens the screen.
        Some(false)
    }

    /// The mirror has no mouse pointer, so get it from Windows. True: it is another one, or at another place.
    unsafe fn look_at_pointer(&mut self, game: isize, place: Area) -> bool {
        let was = (self.cur_visible, self.cur_x, self.cur_y);
        self.cur_visible = false;
        if let Some((cursor, x, y)) = mirror::pointer(game, place) {
            let new = cursor != self.cursor.0;
            if new {
                self.cursor = (cursor, (0, 0));
                let Some(s) = mirror::shape(cursor) else { return was.0 };
                pointer_pixels(&s.bytes, s.w, s.h, s.pitch, s.mono, s.masked, &mut self.pixels);
                if self.upload_pointer(s.w as i32, s.h as i32).is_err() {
                    return was.0;
                }
                self.cursor.1 = s.hot;
            }
            (self.cur_visible, self.cur_x, self.cur_y) = (true, x - self.cursor.1 .0, y - self.cursor.1 .1);
            return new || was != (true, self.cur_x, self.cur_y);
        }
        was.0
    }

    /// Get the newest desktop image, if there is a new one. Waits up to `wait_ms` for one.
    /// Returns true when the picture changed (the screen or the mouse pointer).
    pub fn grab(&mut self, wait_ms: u32) -> bool {
        // In the first 10 ms Windows can report the pointer with a black image. The real one follows some ms later.
        for _ in 0..4 {
            if let Some(changed) = self.grab_once(wait_ms) {
                return changed;
            }
        }
        false
    }

    /// None: only a black image before the first real one.
    fn grab_once(&mut self, wait_ms: u32) -> Option<bool> {
        unsafe {
            if let Some(changed) = self.only.and_then(|game| self.grab_mirror(game, wait_ms)) {
                return Some(changed);
            }
            if self.dupl.is_none() {
                // Capture was lost (UAC prompt, lock screen, mode change). Try again twice a second.
                let now = std::time::Instant::now();
                if now < self.retry_at {
                    if wait_ms > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(wait_ms as u64));
                    }
                    return Some(false);
                }
                self.retry_at = now + std::time::Duration::from_millis(500);
                if self.open().is_err() {
                    return Some(false);
                }
            }
            let dupl = self.dupl.clone().unwrap();
            if self.frame_held {
                // The recorder did not convert the last image. Give it back.
                let _ = dupl.ReleaseFrame();
                self.frame_held = false;
            }
            if self.hidden.is_some() {
                self.look();
                if self.hidden.is_some() {
                    // Nothing to record. The desktop image is not necessary, so Windows does not make one for us.
                    std::thread::sleep(std::time::Duration::from_millis(wait_ms.min(50) as u64));
                    return Some(false);
                }
            }
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            // The first image: give Windows a moment for it.
            let wait_ms = if self.fresh { wait_ms.max(20) } else { wait_ms };
            match dupl.AcquireNextFrame(wait_ms, &mut info, &mut res) {
                Ok(()) => {
                    // After the image: a window that is in the image is also in the list of windows now.
                    let mut changed = self.look();
                    let tex = res.and_then(|r| r.cast::<ID3D11Texture2D>().ok());
                    // LastPresentTime is 0 when only the mouse pointer moved.
                    if let Some(tex) = tex.filter(|_| self.hidden.is_none()) {
                        if info.LastPresentTime != 0 {
                            changed = true;
                            self.fresh = false;
                            if !self.direct && self.ensure_held().is_ok() {
                                self.context.CopyResource(self.held.as_ref().unwrap(), &tex);
                            }
                        }
                        if self.direct {
                            self.desk = Some(tex);
                            // The copy texture is not necessary in direct mode. Free its video memory.
                            if self.held.take().is_some() {
                                self.held_view = None;
                                // Direct3D frees a texture only at the next flush.
                                self.context.Flush();
                            }
                        }
                    }
                    if info.LastMouseUpdateTime != 0 && self.max_streams >= 2 {
                        let (v, x, y) = (
                            info.PointerPosition.Visible.as_bool(),
                            info.PointerPosition.Position.x,
                            info.PointerPosition.Position.y,
                        );
                        // A pointer move changes the picture too.
                        if v != self.cur_visible || (v && (x != self.cur_x || y != self.cur_y)) {
                            changed = true;
                        }
                        self.cur_visible = v;
                        self.cur_x = x;
                        self.cur_y = y;
                    }
                    if info.PointerShapeBufferSize > 0 && self.max_streams >= 2 {
                        let _ = self.update_shape(&dupl, info.PointerShapeBufferSize);
                        changed = true;
                    }
                    if self.hidden.is_some() {
                        let _ = dupl.ReleaseFrame();
                        return Some(false);
                    }
                    if self.fresh {
                        let _ = dupl.ReleaseFrame();
                        self.desk = None;
                        return None;
                    }
                    if self.direct && changed && self.desk.is_some() {
                        // Keep the image until `convert`. When the screen changes faster than we record,
                        // hold it longer (see `holds`), but only if that saves at least one picture.
                        self.frame_held = true;
                        let frame_ms = 1000.0 / self.fps as f64;
                        let useful = info.AccumulatedFrames >= 3 && frame_ms - self.refresh_ms - HOLD_SPARE_MS >= self.refresh_ms;
                        // With a hold, the image is some ms older. A change between both ways in each frame would
                        // make the motion uneven (seen with a game at 144 fps on 240 Hz).
                        self.fast = if useful { self.fast + 1 } else { 0 };
                        self.keep = self.fast > self.fps / 2;
                    } else {
                        let _ = dupl.ReleaseFrame();
                    }
                    Some(changed)
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if self.look() && !self.fresh {
                        // The screen is still, but another part of it counts now. Our copy is as new as the screen.
                        // Without a copy, the next call gets a new image.
                        self.fresh = self.direct;
                        return Some(!self.direct);
                    }
                    if self.hidden.is_some() {
                        return Some(false);
                    }
                    // Windows gives no first image while the screen is fully still.
                    // Then take one screenshot. Without it the clip is black until the screen changes.
                    if self.fresh && self.screenshot().is_ok() {
                        if self.look() || self.hidden.is_some() {
                            // A window came during the screenshot.
                            self.held = None;
                            self.held_view = None;
                            return Some(false);
                        }
                        self.fresh = false;
                        self.shots += 1;
                        return Some(true);
                    }
                    Some(false)
                }
                Err(e) => {
                    crate::log::note(format!("Windows gives no picture of the screen now: {e}"));
                    self.dupl = None;
                    self.desk = None;
                    self.lost_count += 1;
                    Some(false)
                }
            }
        }
    }

    /// Convert the newest desktop image to NV12 and write it into `target`.
    pub fn convert(&mut self, target: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            if self.shader.is_some() {
                let r = self.convert_with_shader(target);
                if r.is_ok() {
                    if !self.keep {
                        // First the GPU command that reads the image, then the release.
                        self.release();
                    }
                    return Ok(());
                }
                // This GPU cannot draw into NV12. Use the video processor from now on.
                crate::log::note(format!("The shader does not work on this graphics card, the video processor takes over: {}", r.unwrap_err()));
                self.shader = None;
                self.keep = false;
                if self.view.as_ref().is_some_and(|v| !v.covers.is_empty()) {
                    // Only the shader can paint the windows over the game black. So the game is hidden from now on, as in
                    // `look`, and this picture comes from a new copy texture, which is black.
                    self.release();
                    (self.hidden, self.held) = (Some(Hidden::Covered(0)), None);
                }
                // The pointer needs another format there.
                let had = self.cur_tex.take().is_some();
                self.make_processor()?;
                if had {
                    self.upload_pointer(self.cur_w, self.cur_h)?;
                }
            }
            self.convert_with_processor(target)
        }
    }

    unsafe fn convert_with_shader(&mut self, target: &ID3D11Texture2D) -> Result<()> {
        // The input: the desktop image of Windows (direct mode) or our copy.
        let desk = self.desk.clone().filter(|_| self.mirrored || self.direct && self.frame_held);
        let source = match desk {
            Some(d) => d,
            None => {
                self.ensure_held()?;
                self.held.clone().unwrap()
            }
        };
        let fit = self.fit();
        let crop = self.crop();
        let whole = crop == [0, 0, self.src_w as i32, self.src_h as i32];
        let covers = self.view.as_ref().map_or(&[][..], |v| &v.covers);
        let (dev, ctx) = (&self.device, &self.context);
        let sh = self.shader.as_mut().unwrap();
        let input = sh.input(dev, &source)?;
        let planes = cached(&mut sh.outputs, 16, target, || {
            // The format of the view chooses the plane: one byte = brightness, two bytes = colour.
            let plane = |format| {
                let desc = D3D11_RENDER_TARGET_VIEW_DESC { Format: format, ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D, ..Default::default() };
                let mut v = None;
                dev.CreateRenderTargetView(target, Some(&desc), Some(&mut v)).map(|_| v.unwrap())
            };
            Ok([plane(DXGI_FORMAT_R8_UNORM)?, plane(DXGI_FORMAT_R8G8_UNORM)?])
        })?;
        let (w, h) = (self.src_w as f32, self.src_h as f32);
        let bars = (fit.2, fit.3) != (self.out_w, self.out_h);
        let on_screen = self.cur_x < self.src_w as i32 && self.cur_y < self.src_h as i32 && self.cur_x + self.cur_w > 0 && self.cur_y + self.cur_h > 0;
        let pointer = sh.pointer.clone().filter(|_| self.cur_visible && on_screen);

        Shader::start(ctx);
        ctx.PSSetSamplers(0, Some(&sh.samplers));
        ctx.PSSetShaderResources(0, Some(&[Some(input.clone()), pointer.clone()]));
        for (i, plane) in planes.iter().enumerate() {
            let (mut pw, mut ph) = ((fit.2 >> i) as f32, (fit.3 >> i) as f32);
            let (mut left, mut top) = ((fit.0 >> i) as f32, (fit.1 >> i) as f32);
            // For a part of the screen: a full picture that is larger than the texture, of which only that part is drawn.
            // A larger picture mixes two pixels of the screen. Half a pixel less at each side: then the edge of the
            // picture is the middle of the last pixel of the game, and nothing from outside of it is in the mix.
            let less = |size: f32, a: i32, b: i32| if !whole && size * 2.0 > (b - a) as f32 { 0.5 } else { 0.0 };
            let (dx, dy) = (less(pw, crop[0], crop[2]), less(ph, crop[1], crop[3]));
            let (kx, ky) = (pw / ((crop[2] - crop[0]) as f32 - 2.0 * dx), ph / ((crop[3] - crop[1]) as f32 - 2.0 * dy));
            let corner = (left - dx * kx, top - dy * ky);
            if !whole {
                (left, top) = (corner.0 - crop[0] as f32 * kx, corner.1 - crop[1] as f32 * ky);
                (pw, ph) = (w * kx, h * ky);
            }
            let frame = [fit.0 >> i, fit.1 >> i, fit.0 + fit.2 >> i, fit.1 + fit.3 >> i].map(|v| v as i32);
            let only = |a: Area| ctx.RSSetScissorRects(Some(&[RECT { left: a[0], top: a[1], right: a[2], bottom: a[3] }]));
            // One sample is the mean of up to 2 x 2 pixels. For a smaller picture take four samples.
            // A stretched picture can be much smaller in one direction only.
            let mut taps = [pw, ph].map(|to| 0.25 / to);
            for (t, step) in taps.iter_mut().zip([w / pw, h / ph]) {
                if step <= 2.01 {
                    *t = 0.0;
                }
            }
            if self.turn % 2 == 1 {
                taps.swap(0, 1);
            }
            // The shader looks only at the first one. So small a step is still the same place.
            if taps[1] > 0.0 && taps[0] == 0.0 {
                taps[0] = 1e-9;
            }
            // The pointer with one more pixel at each side, so a half covered pixel is right too.
            let (x, y, cw, ch) = (self.cur_x as f32, self.cur_y as f32, self.cur_w as f32, self.cur_h as f32);
            let mut area = [
                (x - 1.0) / w, (y - 1.0) / h, (x + cw + 1.0) / w, (y + ch + 1.0) / h,
                -1.0 / cw, -1.0 / ch, 1.0 + 1.0 / cw, 1.0 + 1.0 / ch,
                taps[0], taps[1], self.turn as f32, 0.0,
            ];
            if pointer.is_none() {
                area[..8].fill(0.0);
            }
            if area != sh.area_now[i] {
                sh.area_now[i] = area;
                ctx.UpdateSubresource(&sh.area[i], 0, None, area.as_ptr() as *const _, 0, 0);
            }
            let buffer = [Some(sh.area[i].clone())];
            ctx.VSSetConstantBuffers(0, Some(&buffer));
            ctx.PSSetConstantBuffers(0, Some(&buffer));
            ctx.OMSetRenderTargets(Some(&[Some(plane.clone())]), None);
            if bars {
                // Black, in the plane of the brightness and in the one of the colour.
                ctx.ClearRenderTargetView(plane, &if i == 0 { [16.0 / 255.0, 0.0, 0.0, 0.0] } else { [128.0 / 255.0, 128.0 / 255.0, 0.0, 0.0] });
            }
            if !whole || !covers.is_empty() {
                ctx.RSSetState(&sh.inside);
                only(frame);
            }
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: left, TopLeftY: top, Width: pw, Height: ph, MaxDepth: 1.0, ..Default::default() }]));
            ctx.VSSetShader(&sh.vs[0], None);
            ctx.PSSetShader(&sh.ps[0][i], None);
            ctx.Draw(3, 0);
            if pointer.is_some() {
                ctx.VSSetShader(&sh.vs[1], None);
                ctx.PSSetShader(&sh.ps[1][i], None);
                ctx.Draw(4, 0);
            }
            if !covers.is_empty() {
                // Without an image the shader reads zero, and that is black. The last step, so the pointer cannot
                // bring back a part of the window below it.
                ctx.PSSetShaderResources(0, Some(&[None, None]));
                ctx.VSSetShader(&sh.vs[0], None);
                ctx.PSSetShader(&sh.ps[0][i], None);
                for c in covers {
                    let x = |v: i32| corner.0 + (v - crop[0]) as f32 * kx;
                    let y = |v: i32| corner.1 + (v - crop[1]) as f32 * ky;
                    // One more pixel of the screen and of the picture: at the edge, the scaler mixes both sides.
                    let a = [x(c[0] - 1).floor() as i32 - 1, y(c[1] - 1).floor() as i32 - 1, x(c[2] + 1).ceil() as i32 + 1, y(c[3] + 1).ceil() as i32 + 1];
                    only(both(a, frame));
                    ctx.Draw(3, 0);
                }
                ctx.PSSetShaderResources(0, Some(&[Some(input.clone()), pointer.clone()]));
            }
        }
        ctx.RSSetState(None);
        ctx.OMSetRenderTargets(None, None);
        ctx.PSSetShaderResources(0, Some(&[None, None]));
        Ok(())
    }

    fn convert_with_processor(&mut self, target: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            let ov = cached(&mut self.out_views, 16, target, || {
                let od = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
                };
                let mut ov = None;
                self.vdev.CreateVideoProcessorOutputView(target, self.vp_enum.as_ref().unwrap(), &od, Some(&mut ov)).map(|_| ov.unwrap())
            })?;
            // The input: the image of Windows (direct mode) or our copy. In copy mode, `grab` copies the image of the
            // screen, but not the one of the mirror.
            let mut input = None;
            if let Some(desk) = self.desk.clone().filter(|_| self.mirrored || self.direct && self.frame_held) {
                if self.direct {
                    let mut views = std::mem::take(&mut self.in_views);
                    input = cached(&mut views, 8, &desk, || self.input_view(&desk)).ok();
                    self.in_views = views;
                    if input.is_none() {
                        crate::log::note("The video processor cannot read the image of Windows, so from now on it gets a copy");
                        self.direct = false;
                    }
                }
                if input.is_none() {
                    self.ensure_held()?;
                    self.context.CopyResource(self.held.as_ref().unwrap(), &desk);
                }
            }
            let input = match input {
                Some(v) => v,
                None => {
                    self.ensure_held()?;
                    self.held_view.clone().unwrap()
                }
            };
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: TRUE,
                // Borrow the view. No reference count change.
                pInputSurface: std::mem::transmute_copy(&input),
                ..Default::default()
            };
            let vp = self.vp.as_ref().unwrap();
            let fit = self.fit();
            let place = RECT { left: fit.0 as i32, top: fit.1 as i32, right: (fit.0 + fit.2) as i32, bottom: (fit.1 + fit.3) as i32 };
            let crop = self.crop();
            // The scaler of the driver mixes pixels from outside too. One pixel less at each side keeps them out.
            let less = (self.view.is_some() && (fit.2 as i32 > crop[2] - crop[0] || fit.3 as i32 > crop[3] - crop[1])) as i32;
            let part = part_to_panel([crop[0] + less, crop[1] + less, crop[2] - less, crop[3] - less], self.src_w as i32, self.src_h as i32, self.turn);
            let part = RECT { left: part[0], top: part[1], right: part[2], bottom: part[3] };
            self.vctx.VideoProcessorSetStreamSourceRect(vp, 0, self.view.is_some(), Some(&part));
            self.vctx.VideoProcessorSetStreamDestRect(vp, 0, true, Some(&place));
            self.vctx.VideoProcessorSetStreamRotation(vp, 0, self.turn > 0, D3D11_VIDEO_PROCESSOR_ROTATION(self.turn as i32));
            let mut streams = [stream, D3D11_VIDEO_PROCESSOR_STREAM::default()];
            let mut count = 1;
            // A hidden game has a black picture here, and no pointer belongs on it.
            if let (true, Some(cv)) = (self.cur_visible && self.hidden.is_none(), self.cur_view.as_ref()) {
                // The part of the pointer that is on the screen.
                let [l, t, r, b] = both([self.cur_x, self.cur_y, self.cur_x + self.cur_w, self.cur_y + self.cur_h], crop);
                if r > l && b > t {
                    let src = RECT { left: l - self.cur_x, top: t - self.cur_y, right: r - self.cur_x, bottom: b - self.cur_y };
                    let sx = |v: i32| place.left + (v - crop[0]) * fit.2 as i32 / (crop[2] - crop[0]);
                    let sy = |v: i32| place.top + (v - crop[1]) * fit.3 as i32 / (crop[3] - crop[1]);
                    let dst = RECT { left: sx(l), top: sy(t), right: sx(r).min(self.out_w as i32), bottom: sy(b).min(self.out_h as i32) };
                    if dst.right > dst.left && dst.bottom > dst.top {
                        self.vctx.VideoProcessorSetStreamSourceRect(vp, 1, true, Some(&src));
                        self.vctx.VideoProcessorSetStreamDestRect(vp, 1, true, Some(&dst));
                        streams[1].Enable = TRUE;
                        streams[1].pInputSurface = std::mem::transmute_copy(cv);
                        count = 2;
                    }
                }
            }
            let r = self.vctx.VideoProcessorBlt(vp, &ov, 0, &streams[..count]);
            if !self.keep {
                // Same order as a copy: first the GPU command that reads the image, then the release.
                self.release();
            }
            r
        }
    }
}

/// The size of the recording for a screen. `height` = the wish of the user, 0 = as large as the screen.
/// A smaller picture has the same shape: the GPU scales it. The H.264 encoders of graphics cards take no side
/// with more than 4096 pixels.
fn out_size(w: u32, h: u32, height: u32) -> (u32, u32) {
    let mut s = (w, h);
    if height >= 144 && height < h {
        s = (w * height / h, height);
    }
    let long = s.0.max(s.1);
    if long > 4096 {
        s = (s.0 * 4096 / long, s.1 * 4096 / long);
    }
    (s.0 & !1, s.1 & !1)
}

#[cfg(test)]
mod tests {
    #[test]
    fn sizes() {
        use super::out_size;
        assert_eq!(out_size(1920, 1080, 0), (1920, 1080));
        assert_eq!(out_size(3840, 2160, 1080), (1920, 1080));
        assert_eq!(out_size(1366, 768, 1080), (1366, 768));
        // Very wide screens, and one that stands.
        assert_eq!(out_size(5120, 1440, 0), (4096, 1152));
        assert_eq!(out_size(5120, 1440, 1080), (3840, 1080));
        assert_eq!(out_size(7680, 2160, 1440), (4096, 1152));
        assert_eq!(out_size(2880, 5120, 0), (2304, 4096));
    }

    use super::*;

    #[test]
    fn pointer_shapes() {
        let mut px = vec![];
        // One bit per pixel: first the "keep the screen" mask, then the "invert" mask.
        pointer_pixels(&[0b0011_0000, 0b0101_0000], 4, 1, 1, true, false, &mut px);
        assert_eq!(px, [[0, 0, 0, 255], [255; 4], [0; 4], INVERT]);
        // With a mask in the alpha: 0 = colour, 255 = invert, but black changes nothing.
        let four = [1, 2, 3, 0, 0, 0, 0, 255, 255, 255, 255, 255];
        pointer_pixels(&four, 3, 1, 12, false, true, &mut px);
        assert_eq!(px, [[1, 2, 3, 255], [0; 4], INVERT]);
        // Normal colours. White without alpha is only see-through here.
        pointer_pixels(&[1, 2, 3, 90, 255, 255, 255, 0], 2, 1, 8, false, false, &mut px);
        assert_eq!(px, [[1, 2, 3, 90], [0; 4]]);
        assert_eq!([0.0, 0.5, 1.0, 2.0].map(half), [0, 0x3800, 0x3c00, 0x4000]);
    }

    /// The bytes of our copy texture, as BGRA without the alpha.
    unsafe fn read(c: &Capture) -> Vec<[u8; 3]> {
        let held = c.held.as_ref().unwrap();
        let mut d = D3D11_TEXTURE2D_DESC::default();
        held.GetDesc(&mut d);
        (d.Usage, d.BindFlags, d.CPUAccessFlags) = (D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32);
        let mut t = None;
        c.device.CreateTexture2D(&d, None, Some(&mut t)).unwrap();
        let t = t.unwrap();
        c.context.CopyResource(&t, held);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        c.context.Map(&t, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
        let mut v = Vec::with_capacity((d.Width * d.Height) as usize);
        for y in 0..d.Height as usize {
            let row = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), d.Width as usize * 4);
            v.extend(row.chunks_exact(4).map(|p| [p[0], p[1], p[2]]));
        }
        c.context.Unmap(&t, 0);
        v
    }

    /// The first image is the real screen, also after a loss of the capture. The screenshot shows the same.
    /// Needs a still screen.
    #[test]
    #[ignore]
    fn first_image_is_right() {
        unsafe {
            let mut c = Capture::new(60, 0, true, false, "").unwrap();
            assert!(c.grab(0), "no image from Windows");
            let normal = read(&c);
            assert!(normal.iter().any(|p| *p != [0, 0, 0]), "the first image is black");
            // The same after a loss of the capture.
            for _ in 0..10 {
                c.open().unwrap();
                assert!(c.grab(0), "no image from Windows");
                assert!(read(&c) == normal, "the first image after a new start is wrong");
            }
            assert_eq!(c.shots, 0);
            // Empty the copy, so an old picture cannot pass as the screenshot.
            let black = vec![0u8; (c.src_w * c.src_h * 4) as usize];
            c.context.UpdateSubresource(c.held.as_ref().unwrap(), 0, None, black.as_ptr() as *const _, c.src_w * 4, 0);
            assert!(read(&c).iter().all(|p| *p == [0, 0, 0]));
            let t = std::time::Instant::now();
            c.screenshot().unwrap();
            let ms = t.elapsed().as_secs_f64() * 1e3;
            let shot = read(&c);
            let other = normal.iter().zip(&shot).filter(|(a, b)| a != b).count();
            // In the test picture: the four blocks and the grey (blue, green, red).
            let at = |v: &[[u8; 3]]| [200, 650, 1100, 1550, 40].map(|x| v[200 * c.src_w as usize + x]);
            println!("normal {:?}\nshot   {:?}", at(&normal), at(&shot));
            let colours = shot.iter().step_by(1009).collect::<std::collections::HashSet<_>>().len();
            println!("screenshot {ms:.1} ms, {other} of {} pixels are different, {colours} colours in the sample", shot.len());
            assert!(other * 1000 < shot.len() && colours > 1);
        }
    }

    /// Read an NV12 texture: brightness, then colour.
    unsafe fn read_nv12(c: &Capture, tex: &ID3D11Texture2D) -> (Vec<u8>, Vec<u8>) {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut d);
        (d.Usage, d.BindFlags, d.CPUAccessFlags) = (D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32);
        let mut t = None;
        c.device.CreateTexture2D(&d, None, Some(&mut t)).unwrap();
        let t = t.unwrap();
        c.context.CopyResource(&t, tex);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        c.context.Map(&t, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
        let rows = |from: usize, n: usize| -> Vec<u8> {
            (from..from + n).flat_map(|y| std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), d.Width as usize).to_vec()).collect()
        };
        let v = (rows(0, d.Height as usize), rows(d.Height as usize, d.Height as usize / 2));
        c.context.Unmap(&t, 0);
        v
    }

    /// One bit at the edge of the game is enough for a new picture.
    #[test]
    #[ignore]
    fn one_pixel_changes() {
        unsafe {
            let (mut d, mut ctx) = (None, None);
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, None, D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut d), None, Some(&mut ctx)).unwrap();
            let (d, ctx) = (d.unwrap(), ctx.unwrap());
            let mut sh = Shader::new(&d).unwrap();
            let a = texture(&d, 41, 23, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
            let b = texture(&d, 41, 23, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
            let mut picture = [[128u8; 4]; 41 * 23];
            ctx.UpdateSubresource(&a, 0, None, picture.as_ptr() as _, 41 * 4, 0);
            let mut same = || sh.same(&d, &ctx, &a, &b, (41, 23), 10).unwrap();
            for pixel in [0, 40, 41 * 11 + 20, 41 * 22, 41 * 23 - 1] {
                for channel in 0..4 {
                    picture[pixel][channel] ^= 1;
                    ctx.UpdateSubresource(&b, 0, None, picture.as_ptr() as _, 41 * 4, 0);
                    assert_eq!(same(), channel == 3);
                    picture[pixel][channel] ^= 1;
                }
            }
        }
    }

    /// The shader makes the same picture as an exact calculation, also with a half see-through pointer,
    /// at the screen edges, and smaller. The video processor is measured too.
    #[test]
    #[ignore]
    fn shader_picture_is_right() {
        unsafe {
            // The last two are stretched: wider, and with less than half of the lines.
            for (height, places, stretch) in [
                (0, vec![(301, 203), (300, 200), (-13, -9), (1900, 1061)], None), (720, vec![(301, 203)], None), (360, vec![(302, 203)], None),
                (0, vec![(301, 203), (-13, -9)], Some((2560, 1080))), (0, vec![(302, 203)], Some((1920, 480))),
            ] {
                let mut made = Vec::new();
                for shader in [true, false] {
                    let mut c = Capture::new(60, height, shader, false, "").unwrap();
                    if let Some(out) = stretch {
                        c.wide = Some([(c.src_w, c.src_h), out]);
                        (c.out_w, c.out_h) = out;
                        c.prepare().unwrap();
                    }
                    c.ensure_held().unwrap();
                    let (w, h) = (c.src_w as usize, c.src_h as usize);
                    // Soft areas, fine lines, noise and hard colour edges.
                    let mut r = 1u32;
                    let desk: Vec<[u8; 4]> = (0..w * h)
                        .map(|i| {
                            let (x, y) = (i % w, i / w);
                            r = r.wrapping_mul(1664525).wrapping_add(1013904223);
                            match (x * 4 / w, y * 2 / h) {
                                (0, 0) => [(x / 2) as u8, (y / 3) as u8, ((x + y) / 7) as u8, 255],
                                (1, 0) => [if x % 5 == 0 { 255 } else { 20 }, 200, if y % 7 == 0 { 0 } else { 180 }, 255],
                                (2, 0) => [(r >> 24) as u8, (r >> 16) as u8, (r >> 8) as u8, 255],
                                (_, 0) => [[0, 0, 255, 255], [255, 0, 0, 255], [0, 255, 0, 255], [255; 4], [0, 0, 0, 255]][(x / 31 + y / 17) % 5],
                                _ => [((x * y) >> 9) as u8, (x / 9 * 5) as u8, (y / 11 * 9) as u8, 255],
                            }
                        })
                        .collect();
                    c.context.UpdateSubresource(c.held.as_ref().unwrap(), 0, None, desk.as_ptr() as *const _, (w * 4) as u32, 0);
                    let (cw, ch) = (32usize, 33usize);
                    let pointer: Vec<[u8; 4]> = (0..cw * ch)
                        .map(|i| match (i % cw / 5 + i / cw / 4) % 5 {
                            4 => INVERT,
                            k => [250, (i % cw * 8) as u8, 30, [0, 90, 180, 255][k]],
                        })
                        .collect();
                    c.pixels = pointer.clone();
                    c.cur_tex = None;
                    c.cur_visible = true;
                    c.upload_pointer(cw as i32, ch as i32).unwrap();
                    let desc = D3D11_TEXTURE2D_DESC {
                        Width: c.out_w,
                        Height: c.out_h,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_NV12,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                        ..Default::default()
                    };
                    let mut t = None;
                    c.device.CreateTexture2D(&desc, None, Some(&mut t)).unwrap();
                    let target = t.unwrap();
                    let (ow, oh) = (c.out_w as usize, c.out_h as usize);
                    for (n, &(px, py)) in places.iter().enumerate() {
                        (c.cur_x, c.cur_y) = (px, py);
                        c.convert(&target).unwrap();
                        assert_eq!(c.shader.is_some(), shader, "the shader does not work on this GPU");
                        let got = read_nv12(&c, &target);
                        // The exact picture: the mean of the area that each pixel covers.
                        let full: Vec<[f64; 3]> = (0..w * h)
                            .map(|i| {
                                let (x, y) = ((i % w) as i32 - px, (i / w) as i32 - py);
                                let d = desk[i];
                                let p = if x >= 0 && y >= 0 && x < cw as i32 && y < ch as i32 { pointer[y as usize * cw + x as usize] } else { [0; 4] };
                                if p == INVERT {
                                    return [0, 1, 2].map(|k| 1.0 - d[k] as f64 / 255.0);
                                }
                                let a = p[3] as f64 / 255.0;
                                [0, 1, 2].map(|k| (d[k] as f64 * (1.0 - a) + p[k] as f64 * a) / 255.0)
                            })
                            .collect();
                        let mean = |x0: f64, x1: f64, y0: f64, y1: f64| {
                            let (mut s, mut a) = ([0.0; 3], 0.0);
                            for y in y0.floor() as usize..(y1.ceil() as usize).min(h) {
                                for x in x0.floor() as usize..(x1.ceil() as usize).min(w) {
                                    let k = ((x + 1) as f64).min(x1) - (x as f64).max(x0);
                                    let k = k * (((y + 1) as f64).min(y1) - (y as f64).max(y0));
                                    a += k;
                                    (0..3).for_each(|i| s[i] += full[y * w + x][i] * k);
                                }
                            }
                            s.map(|v| v / a)
                        };
                        let (sx, sy) = (w as f64 / ow as f64, h as f64 / oh as f64);
                        let luma = |c: [f64; 3]| c[2] * 0.2126 + c[1] * 0.7152 + c[0] * 0.0722;
                        let (mut e, mut top) = ([0.0f64; 2], [0.0f64; 2]);
                        for y in 0..oh {
                            for x in 0..ow {
                                let want = luma(mean(x as f64 * sx, (x + 1) as f64 * sx, y as f64 * sy, (y + 1) as f64 * sy)) * 219.0 + 16.0;
                                let d = (got.0[y * ow + x] as f64 - want).abs();
                                e[0] += d * d / (ow * oh) as f64;
                                top[0] = top[0].max(d);
                            }
                        }
                        for y in 0..oh / 2 {
                            for x in 0..ow / 2 {
                                let c = mean((x * 2) as f64 * sx, (x * 2 + 2) as f64 * sx, (y * 2) as f64 * sy, (y * 2 + 2) as f64 * sy);
                                let l = luma(c);
                                for (k, want) in [(c[0] - l) / 1.8556, (c[2] - l) / 1.5748].into_iter().enumerate() {
                                    let d = (got.1[y * ow + x * 2 + k] as f64 - want * 224.0 - 128.0).abs();
                                    e[1] += d * d / (ow * oh / 2) as f64;
                                    top[1] = top[1].max(d);
                                }
                            }
                        }
                        println!(
                            "{ow}x{oh}, pointer {px},{py}, {}: difference to the exact picture: brightness {:.2} (max {:.1}), colour {:.2} (max {:.1})",
                            c.method(), e[0].sqrt(), top[0], e[1].sqrt(), top[1]
                        );
                        if shader && height == 0 && stretch.is_none() {
                            assert!(top[0] < 1.6 && top[1] < 1.6);
                        }
                        made.push((shader, n, got));
                    }
                }
                let half = made.len() / 2;
                for i in 0..half {
                    let diff = |a: &[u8], b: &[u8]| a.iter().zip(b).map(|(a, b)| a.abs_diff(*b) as f64).sum::<f64>() / a.len() as f64;
                    println!("  shader to video processor, mean: brightness {:.3}, colour {:.3}", diff(&made[i].2 .0, &made[half + i].2 .0), diff(&made[i].2 .1, &made[half + i].2 .1));
                }
            }
        }
    }

    /// The graphics card refuses to read the image of Windows. Here that image is a texture that no view can read.
    /// First the shader fails while a window is over the game, then the video processor with the mirror.
    #[test]
    #[ignore]
    fn images_that_nobody_can_read() {
        unsafe {
            for direct in [true, false] {
                let mut c = Capture::new(60, 0, true, false, "").unwrap();
                let (w, h) = (c.src_w, c.src_h);
                let of = |c: &Capture, format, usage, bind: D3D11_BIND_FLAG, grey: u8| {
                    let desc = D3D11_TEXTURE2D_DESC {
                        Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: format, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: usage, BindFlags: bind.0 as u32, CPUAccessFlags: if usage == D3D11_USAGE_STAGING { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 }, ..Default::default()
                    };
                    let px = vec![grey; (w * h * 4) as usize];
                    let data = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr() as *const _, SysMemPitch: w * 4, SysMemSlicePitch: 0 };
                    let mut t = None;
                    c.device.CreateTexture2D(&desc, (usage == D3D11_USAGE_STAGING).then_some(&data as *const _), Some(&mut t)).unwrap();
                    t.unwrap()
                };
                let target = of(&c, DXGI_FORMAT_NV12, D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET, 0);
                let image = |c: &Capture, grey| of(c, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_USAGE_STAGING, D3D11_BIND_FLAG(0), grey);
                c.only(0);
                c.hidden = None;
                c.view = Some(View { crop: [0, 0, w as i32, h as i32], covers: vec![[100, 100, 300, 200]] });
                // A white pointer in the middle of the game.
                c.pixels = vec![[255; 4]; 32 * 32];
                c.upload_pointer(32, 32).unwrap();
                (c.cur_visible, c.cur_x, c.cur_y) = (true, 500, 400);
                // In copy mode it is our copy that cannot be read.
                let white = image(&c, 255);
                (c.direct, c.frame_held) = (direct, direct);
                if direct { c.desk = Some(white) } else { c.held = Some(white) }
                c.convert(&target).unwrap();
                assert!(c.shader.is_none() && matches!(c.hidden, Some(Hidden::Covered(_))) && !c.frame_held);
                let (luma, _) = read_nv12(&c, &target);
                assert!(luma.iter().all(|l| *l == 16), "the window over the game or the pointer is in the picture");

                (c.hidden, c.view, c.mirrored, c.cur_visible) = (None, None, true, false);
                for grey in [100, 200] {
                    c.desk = Some(image(&c, grey));
                    c.convert(&target).unwrap();
                    assert!(!c.direct);
                    let (luma, _) = read_nv12(&c, &target);
                    let want = 16.0 + grey as f64 * 219.0 / 255.0;
                    assert!(luma.iter().all(|l| (*l as f64 - want).abs() < 2.0), "{} is not {want}", luma[0]);
                }
            }
        }
    }

    /// "Only the game": the picture shows the part with the game, in full size, and the windows over it are black.
    /// The "screen" is a texture of this test: red, and green where the game is.
    #[test]
    #[ignore]
    fn only_the_game_is_in_the_picture() {
        unsafe {
            // At last the screen is in a mode of 4:3 that it stretches.
            for (shader, wide) in [(true, None), (false, None), (true, Some([(1280, 960), (1920, 1080)])), (false, Some([(1280, 960), (1920, 1080)]))] {
                let mut c = Capture::new(60, 0, shader, false, "").unwrap();
                c.wide = wide;
                c.only(0);
                c.ensure_held().unwrap();
                assert!(read(&c).iter().all(|p| *p == [0, 0, 0]), "a new picture is not black");
                let (w, h) = (c.src_w as i32, c.src_h as i32);
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: c.out_w, Height: c.out_h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_NV12, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32, ..Default::default()
                };
                let mut t = None;
                c.device.CreateTexture2D(&desc, None, Some(&mut t)).unwrap();
                let target = t.unwrap();
                // The full screen, a window with the same shape, and a square one that gets bars.
                for crop in [[0, 0, w, h], [w / 4, h / 8, w * 3 / 4, h * 5 / 8], [301, 100, 1001, 800], [1240, 660, 1880, 1020], [200, 40, 1480, 1000]] {
                    let cover = [crop[0] + 100, crop[1] + 60, crop[0] + 260, crop[1] + 140];
                    let game: Vec<[u8; 4]> = (0..w * h)
                        .map(|i| (i % w, i / w))
                        .map(|(x, y)| {
                            let game = x >= crop[0] && x < crop[2] && y >= crop[1] && y < crop[3];
                            let window = shader && x >= cover[0] && x < cover[2] && y >= cover[1] && y < cover[3];
                            if game && !window { [0, 255, 0, 255] } else { [0, 0, 255, 255] }
                        })
                        .collect();
                    c.context.UpdateSubresource(c.held.as_ref().unwrap(), 0, None, game.as_ptr() as *const _, (w * 4) as u32, 0);
                    c.view = Some(View { crop, covers: if shader { vec![cover] } else { vec![] } });
                    c.convert(&target).unwrap();
                    assert_eq!(c.shader.is_some(), shader);
                    let (luma, colour) = read_nv12(&c, &target);
                    let (fx, fy, fw, fh) = c.fit();
                    let (ow, oh) = (c.out_w as i32, c.out_h as i32);
                    let k = [fw as f64 / (crop[2] - crop[0]) as f64, fh as f64 / (crop[3] - crop[1]) as f64];
                    if crop[0] == 200 {
                        // A game of 1280 x 960.
                        assert_eq!((fw as i32, fh as i32), if wide.is_some() { (ow, oh) } else { (1440, 1080) });
                    }
                    let (mut green, mut black, mut other) = (0, 0, 0);
                    for y in 0..oh {
                        for x in 0..ow {
                            let at = |v: i32, from: u32, start: i32, k: f64| (v - from as i32) as f64 / k + start as f64;
                            let (sx, sy) = (at(x, fx, crop[0], k[0]), at(y, fy, crop[1], k[1]));
                            let near = |v: f64, e: i32| (v - e as f64).abs() < 5.0;
                            // The edge of a window over the game: black or green, but no sign of red.
                            let (l, v) = (luma[(y * ow + x) as usize] as i32, colour[(y / 2 * ow + x / 2 * 2 + 1) as usize] as i32);
                            if shader && cover.iter().enumerate().any(|(i, e)| near(if i % 2 == 0 { sx } else { sy }, *e)) {
                                let ok = |want: (i32, i32)| (l - want.0).abs() <= 2 && (v - want.1).abs() <= 2;
                                other += !(ok((173, 26)) || ok((16, 128)) || ok((173, 128)) || ok((16, 26))) as i32;
                                continue;
                            }
                            let inside = x >= fx as i32 && y >= fy as i32 && x < (fx + fw) as i32 && y < (fy + fh) as i32;
                            let boxed = shader && sx > cover[0] as f64 && sx < cover[2] as f64 && sy > cover[1] as f64 && sy < cover[3] as f64;
                            let want = if inside && !boxed { (173, 26) } else { (16, 128) };
                            if (l - want.0).abs() > 2 || (v - want.1).abs() > 2 {
                                other += 1;
                            } else if want.0 == 16 {
                                black += 1;
                            } else {
                                green += 1;
                            }
                        }
                    }
                    println!("{}, {crop:?}: {green} pixels of the game, {black} black, {other} wrong", c.method());
                    assert_eq!(other, 0);
                }
            }
        }
    }

    /// Measurement: the cost of each call for one frame, at 60 fps. Needs motion on the screen.
    #[test]
    #[ignore]
    fn call_costs() {
        unsafe {
            let mut c = Capture::new(60, 0, true, false, "").unwrap();
            assert!(c.grab(0));
            let desc = D3D11_TEXTURE2D_DESC {
                Width: c.out_w,
                Height: c.out_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let mut t = None;
            c.device.CreateTexture2D(&desc, None, Some(&mut t)).unwrap();
            let target = t.unwrap();
            c.convert(&target).unwrap();
            let ov = c.out_views[0].1.clone();
            let (dupl, vp) = (c.dupl.clone().unwrap(), c.vp.clone().unwrap());
            let mut last = 0u64;
            let mut cyc = || {
                let mut c = 0u64;
                crate::recorder::QueryThreadCycleTime(windows::Win32::System::Threading::GetCurrentThread(), &mut c);
                c - std::mem::replace(&mut last, c)
            };
            let (mut sums, mut new, mut none) = ([0u64; 6], 0u32, 0u32);
            let start = std::time::Instant::now();
            for n in 0..600u64 {
                if n == 60 {
                    (sums, new, none) = ([0; 6], 0, 0);
                }
                std::thread::sleep(std::time::Duration::from_micros(n * 16_667).saturating_sub(start.elapsed()));
                sums[0] += cyc();
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut res = None;
                if dupl.AcquireNextFrame(0, &mut info, &mut res).is_err() {
                    sums[2] += cyc();
                    none += 1;
                    continue;
                }
                sums[1] += cyc();
                new += 1;
                let tex: ID3D11Texture2D = res.unwrap().cast().unwrap();
                let key = tex.as_raw() as usize;
                if !c.in_views.iter().any(|v| v.0 == key) {
                    let v = c.input_view(&tex).unwrap();
                    c.in_views.push((key, v));
                }
                let input = c.in_views.iter().find(|v| v.0 == key).unwrap().1.clone();
                let stream = D3D11_VIDEO_PROCESSOR_STREAM { Enable: TRUE, pInputSurface: std::mem::transmute_copy(&input), ..Default::default() };
                sums[3] += cyc();
                c.vctx.VideoProcessorBlt(&vp, &ov, 0, &[stream]).unwrap();
                sums[4] += cyc();
                let _ = dupl.ReleaseFrame();
                sums[5] += cyc();
            }
            println!("{new} new images, {none} times nothing new. Thousand cycles per call:");
            for (name, s, k) in [
                ("wait", sums[0], new + none),
                ("AcquireNextFrame, new image", sums[1], new),
                ("AcquireNextFrame, nothing", sums[2], none),
                ("find the view", sums[3], new),
                ("VideoProcessorBlt", sums[4], new),
                ("ReleaseFrame", sums[5], new),
            ] {
                println!("  {name}: {:.0}", s as f64 / k.max(1) as f64 / 1000.0);
            }
        }
    }

    /// Windows gives a screen to a process only one time, and to another process at the same time.
    /// So a recorder thread that hangs keeps it, see `Stuck` in app.rs.
    #[test]
    #[ignore]
    fn a_process_gets_a_screen_once() {
        let new = || Capture::new(60, 0, true, false, "").map(drop);
        let first = Capture::new(60, 0, true, false, "").unwrap();
        let second = std::thread::spawn(move || new().map_err(|e| e.code().0 as u32)).join().unwrap();
        assert_eq!(second, Err(0x80070057));
        let me = std::env::current_exe().unwrap();
        if std::env::var("OPENCLIP_TEST_CHILD").is_err() {
            let mut c = std::process::Command::new(me);
            let ok = c.args(["--ignored", "a_process_gets_a_screen_once"]).env("OPENCLIP_TEST_CHILD", "1").status().unwrap();
            assert!(ok.success());
        }
        drop(first);
        assert!(new().is_ok());
    }

    /// Measurement: the time of the Direct3D device creation, with different options.
    /// Run each test in its own process: the first creation in a process loads the driver.
    unsafe fn make(explicit: bool, flags: D3D11_CREATE_DEVICE_FLAG, name: &str) {
        let t = std::time::Instant::now();
        let adapter: Option<IDXGIAdapter> = if explicit {
            let f: IDXGIFactory1 = CreateDXGIFactory1().unwrap();
            Some(f.EnumAdapters(0).unwrap())
        } else {
            None
        };
        let t1 = t.elapsed();
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            adapter.as_ref(),
            if explicit { windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE },
            HMODULE::default(),
            flags,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .unwrap();
        println!("{name}: adapter {:.1} ms, device {:.1} ms", t1.as_secs_f64() * 1e3, (t.elapsed() - t1).as_secs_f64() * 1e3);
    }
    const NORMAL: D3D11_CREATE_DEVICE_FLAG = D3D11_CREATE_DEVICE_FLAG(
        D3D11_CREATE_DEVICE_BGRA_SUPPORT.0 | D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS.0,
    );
    #[test]
    fn dev_default() {
        unsafe { make(false, NORMAL, "as OpenClip does it") }
    }
    #[test]
    fn dev_adapter() {
        unsafe { make(true, NORMAL, "with the adapter given") }
    }
    #[test]
    fn dev_plain() {
        unsafe { make(false, D3D11_CREATE_DEVICE_FLAG(0), "no options") }
    }
    #[test]
    fn dev_threads() {
        unsafe { make(false, D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, "driver threads allowed") }
    }
}

#[cfg(test)]
mod shape_tests {
    use super::*;

    #[test]
    fn other_shapes_get_bars() {
        let hd = (1920, 1080);
        let fit = |src: (u32, u32), out| fit((src.0 as u64, src.1 as u64), out);
        assert_eq!(fit(hd, hd), (0, 0, 1920, 1080));
        assert_eq!(fit((2560, 1440), hd), (0, 0, 1920, 1080));
        // 1366 x 768 is 16:9 but for one pixel.
        assert_eq!(fit((1366, 768), hd), (0, 0, 1920, 1080));
        assert_eq!(fit((3440, 1440), hd), (0, 138, 1920, 802));
        assert_eq!(fit((1080, 1920), hd), (656, 0, 606, 1080));
        assert_eq!(fit(hd, (3440, 1440)), (440, 0, 2560, 1440));
        for src in [(1080, 1920), (3440, 1440), (5120, 1440), (1280, 1024), (800, 1280)] {
            for out in [hd, (2560, 1440), (1080, 1920), (3440, 1440)] {
                let (x, y, w, h) = fit(src, out);
                assert!(x + w <= out.0 && y + h <= out.1 && (x | y | w | h) & 1 == 0, "{src:?} in {out:?}");
            }
        }
    }

    #[test]
    fn stretched_screens() {
        let hd = (1920, 1080);
        // 4:3 and 5:4, also with more pixels than the screen has, and 16:10.
        for now in [(1280, 960), (1024, 768), (1280, 1024), (1920, 1440), (1680, 1050)] {
            assert_eq!(stretched(now, hd), Some(hd), "{now:?}");
        }
        // The shape of the screen, and one that is wider: a wrong answer of the screen must do no harm.
        for now in [hd, (1280, 720), (1366, 768), (2560, 1440), (3440, 1440)] {
            assert_eq!(stretched(now, hd), None, "{now:?}");
        }
        assert_eq!(stretched((1280, 1024), (1280, 1024)), None);
        assert_eq!(stretched((1920, 1080), (3440, 1440)), Some((3440, 1440)));
        // A turned screen. Its size comes not turned, or turned when the panel is built that way.
        for native in [hd, (1080, 1920)] {
            assert_eq!(stretched((960, 1280), native), Some((1080, 1920)));
            assert_eq!(stretched((1080, 1920), native), None);
        }
    }

    /// The real screen of this PC says for which size it was made, and in its own shape nothing is stretched.
    #[test]
    #[ignore]
    fn this_screen() {
        let c = Capture::new(60, 0, true, true, "").unwrap();
        println!("{:?}, made for {:?}", c.sized, crate::screens::native(&c.sized.0));
        assert_eq!(c.sized.1, (c.src_w, c.src_h));
        assert!(crate::screens::native(&c.sized.0).is_some());
        assert_eq!(unsafe { crate::screens::size_at(0) }, c.sized);
        assert_eq!((c.wide, c.out_w, c.out_h), (None, c.src_w & !1, c.src_h & !1));
    }

    /// A picture of 3 x 2 on a turned panel, as in the documentation of Windows for each rotation.
    #[test]
    fn turned_pictures() {
        let px = [1, 2, 3, 4, 5, 6];
        assert!(to_panel(&px, 3, 2, 0).is_none());
        assert_eq!(to_panel(&px, 3, 2, 1).unwrap(), [3, 6, 2, 5, 1, 4]);
        assert_eq!(to_panel(&px, 3, 2, 2).unwrap(), [6, 5, 4, 3, 2, 1]);
        assert_eq!(to_panel(&px, 3, 2, 3).unwrap(), [4, 1, 5, 2, 6, 3]);
        // A part of it is at the same place as its pixels: here the "3" in the right upper corner.
        for (turn, want) in [(0, [2, 0, 3, 1]), (1, [0, 0, 1, 1]), (2, [0, 1, 1, 2]), (3, [1, 2, 2, 3])] {
            assert_eq!(part_to_panel([2, 0, 3, 1], 3, 2, turn), want);
        }
    }
}

#[cfg(test)]
mod spare_tests {
    use super::*;

    /// On an own desktop that is never shown, Windows refuses the screen, as on the lock screen. All tries must use one
    /// device, and it must work when the screen is back. No picture of the screen is taken.
    #[test]
    #[ignore]
    fn no_screen_keeps_the_device() {
        use windows::Win32::System::StationsAndDesktops::*;
        unsafe {
            let own = CreateDesktopW(windows::core::w!("openclip_test_spare"), None, None, DESKTOP_CONTROL_FLAGS(0), 0x1ff, None).unwrap();
            let id = own.0 as isize;
            let first = std::thread::spawn(move || {
                SetThreadDesktop(HDESK(id as *mut _)).unwrap();
                let mut first = None;
                for n in 1..=100 {
                    assert!(Capture::new(60, 0, true, false, "").is_err(), "this desktop has a screen");
                    let spare = SPARE.lock().unwrap();
                    let (d, _, tries) = spare.as_ref().unwrap();
                    assert_eq!(tries, &n);
                    assert_eq!(*first.get_or_insert(d.as_raw() as isize), d.as_raw() as isize);
                }
                first.unwrap()
            });
            let first = first.join().unwrap();
            let _ = CloseDesktop(own);
            let c = Capture::new(60, 0, true, false, "").unwrap();
            assert_eq!(c.device.as_raw() as isize, first);
            assert!(SPARE.lock().unwrap().is_none());
        }
    }

    /// No encoder takes so many pictures per second. All tries of the recorder must use one device.
    #[test]
    #[ignore]
    fn no_encoder_keeps_the_device() {
        use std::sync::atomic::Ordering::Relaxed;
        let cfg = crate::recorder::Config { fps: 1_000_000, format: 0, sound: Default::default(), test: false, ..crate::app::config(&Default::default()) };
        let shared = crate::recorder::Shared::new();
        let s = shared.clone();
        let t = std::thread::spawn(move || crate::recorder::run(cfg, s));
        let mut first = None;
        for n in 1..=3 {
            while shared.fails.load(Relaxed) < n {
                assert_ne!(shared.state.load(Relaxed), crate::recorder::STATE_RECORDING, "this encoder works");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let spare = SPARE.lock().unwrap();
            let (d, _, tries) = spare.as_ref().unwrap();
            assert_eq!((*tries, *first.get_or_insert(d.as_raw() as isize)), (n * 15, d.as_raw() as isize));
        }
        shared.quit.store(true, Relaxed);
        t.join().unwrap();
        // The old one is still here, so a new one has another address.
        let mut old = None;
        for n in 4..=11 {
            let c = Capture::new(60, 0, true, false, "").unwrap();
            assert_eq!(c.device.as_raw() as isize == first.unwrap(), n < 11, "try {n}");
            old.get_or_insert(c.device.clone());
            c.keep_device("");
        }
        *SPARE.lock().unwrap() = None;
    }
}
