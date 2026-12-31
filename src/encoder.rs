//! H.264, HEVC and AV1 encode with Media Foundation, on the graphics card, or H.264 on the processor.
//! This works with NVIDIA, AMD and Intel GPUs and needs no extra files.

use crate::codec::Format;
use crate::mf::{self, pack};
use windows::core::{Interface, Result, GUID, PWSTR, VARIANT};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;

#[derive(Clone, Copy, PartialEq)]
pub enum RateControl {
    /// Constant quality. Bitrate follows the picture content.
    Quality(u32),
    /// Constant quality with an upper bitrate limit, in bit/s.
    QualityMax(u32, u32),
    /// Variable bitrate with a mean and a peak, in bit/s.
    PeakVbr(u32, u32),
    /// Variable bitrate with a mean, in bit/s.
    Vbr(u32),
}

impl RateControl {
    /// The bitrate of the settings, in Mbit/s. The encoder uses less for a still screen and keeps this mean for full motion.
    /// Thus the replay buffer has an upper limit: bitrate x clip length.
    pub fn mean(mbit: u32) -> Self {
        RateControl::PeakVbr(mbit * 1_000_000, mbit * 1_500_000)
    }
}

/// The encoder of Windows that runs on the processor, as the settings write it.
pub const PROCESSOR: &str = "Processor";

/// The encoders of this PC for a format, and their names: the ones of the graphics cards, or the one on the processor.
unsafe fn all(processor: bool, format: Format) -> Result<Vec<(IMFActivate, String)>> {
    // The other formats are too much work for the processor.
    if processor && format != Format::H264 {
        return Ok(vec![]);
    }
    let out_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: format.id() };
    let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let kind = if processor { MFT_ENUM_FLAG_SYNCMFT } else { MFT_ENUM_FLAG_HARDWARE };
    MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, kind | MFT_ENUM_FLAG_SORTANDFILTER, None, Some(&out_info), &mut acts, &mut count)?;
    if acts.is_null() {
        return Ok(vec![]);
    }
    let mut v = vec![];
    for act in std::slice::from_raw_parts_mut(acts, count as usize).iter_mut().filter_map(|a| a.take()) {
        let (mut name, mut p, mut len) = (String::new(), PWSTR::null(), 0);
        if processor {
            name = PROCESSOR.into();
        } else if act.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut len).is_ok() {
            name = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
        }
        v.push((act, name));
    }
    CoTaskMemFree(Some(acts as *const _));
    // Windows has one. More would be of other programs.
    if processor {
        v.truncate(1);
    }
    Ok(v)
}

/// The names of all encoders that the user can choose, for each format. And can Windows play it?
pub fn names() -> [(Vec<String>, bool); 3] {
    unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        let v = crate::codec::ALL.map(|(f, _)| ([false, true].into_iter().flat_map(|p| all(p, f).unwrap_or_default()).map(|e| e.1).collect(), plays(f)));
        let _ = MFShutdown();
        v
    }
}

/// The format for the setting. Media Foundation must run.
pub fn pick(setting: u32) -> Format {
    let av1 = || unsafe { all(false, Format::Av1).is_ok_and(|l| !l.is_empty() && l.iter().all(|e| crate::codec::good_av1(&e.1))) && plays(Format::Av1) };
    Format::of(crate::codec::choose(setting, setting == crate::codec::AUTO && av1()))
}

/// Does Windows have a decoder? For HEVC and AV1 it is an extension from the Microsoft Store.
unsafe fn plays(format: Format) -> bool {
    let info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: format.id() };
    let (mut acts, mut count): (*mut Option<IMFActivate>, u32) = (std::ptr::null_mut(), 0);
    let r = MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ALL, Some(&info), None, &mut acts, &mut count);
    if !acts.is_null() {
        std::slice::from_raw_parts_mut(acts, count as usize).iter_mut().for_each(|a| drop(a.take()));
        CoTaskMemFree(Some(acts as *const _));
    }
    r.is_ok() && count > 0
}

/// Is this encoder a part of the graphics card with the pictures?
unsafe fn same_card(act: &IMFActivate, device: &ID3D11Device) -> bool {
    #[cfg(test)]
    if tests::ELSEWHERE.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    let card = || device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc();
    let (mut p, mut len) = (PWSTR::null(), 0);
    let (Ok(card), Ok(())) = (card(), act.GetAllocatedString(&MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, &mut p, &mut len)) else { return true };
    // For example "VEN_10DE".
    let vendor = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const _));
    u32::from_str_radix(vendor.trim_start_matches("VEN_"), 16).map_or(true, |v| v == card.VendorId)
}

pub struct Encoder {
    activate: IMFActivate,
    mft: IMFTransform,
    api: ICodecAPI,
    /// The encoder can make a keyframe on request. Then the recorder decides when keyframes come.
    pub can_force: bool,
    /// None: the encoder on the processor. It gives each frame at once.
    events: Option<IMFMediaEventGenerator>,
    /// The encoder cannot read the textures of this graphics card, so each picture goes through the RAM.
    by_ram: bool,
    /// Room for one frame of the encoder on the processor.
    room: Option<IMFSample>,
    alloc: IMFVideoSampleAllocatorEx,
    _manager: IMFDXGIDeviceManager,
    need_input: u32,
    /// Frames that are in the encoder now.
    pending: u32,
    /// The newest input frame. With it the encoder can repeat the picture, also as a keyframe.
    last: Option<IMFSample>,
    frame_time: i64,
    pub name: String,
    /// Not always the wanted one.
    pub format: Format,
    pub notes: Vec<String>,
}

unsafe fn video_type(subtype: &GUID, w: u32, h: u32, fps: u32) -> Result<IMFMediaType> {
    let t = mf::media_type(&MFMediaType_Video, subtype)?;
    t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
    t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    Ok(t)
}

impl Encoder {
    /// `want` is a name of `names`. Empty = the first encoder that accepts our GPU. When there is none for the format, it is H.264.
    pub fn new(device: &ID3D11Device, w: u32, h: u32, fps: u32, rc: RateControl, gop_frames: u32, format: Format, want: &str) -> Result<Self> {
        unsafe {
            let mut failed = None;
            if !want.is_empty() {
                let r = all(want == PROCESSOR, format).and_then(|v| Self::first(device, w, h, fps, rc, gop_frames, format, v.into_iter().filter(|e| e.1 == want).collect(), true));
                match r {
                    Ok(e) => return Ok(e),
                    Err(e) => failed = Some(format!("The chosen encoder does not work, so this is automatic: {want}: {e}")),
                }
            }
            let list = all(false, format)?;
            crate::stamp("encoder list read");
            let mut e = match Self::first(device, w, h, fps, rc, gop_frames, format, list, false) {
                Err(e) if format != Format::H264 => {
                    let mut h = Self::new(device, w, h, fps, rc, gop_frames, Format::H264, "")?;
                    h.notes.push(format!("{} does not work, so the clips are H.264: {e}", format.name()));
                    h
                }
                r => r?,
            };
            e.notes.extend(failed);
            Ok(e)
        }
    }

    /// The first of these encoders that works. `chosen`: by the user, so it can also be at another graphics card.
    unsafe fn first(device: &ID3D11Device, w: u32, h: u32, fps: u32, rc: RateControl, gop_frames: u32, format: Format, list: Vec<(IMFActivate, String)>, chosen: bool) -> Result<Self> {
        let manager = mf::manager(device)?;
        let mut last_err = windows::core::Error::from(MF_E_TOPO_CODEC_NOT_FOUND);
        for (act, name) in list {
            let processor = name == PROCESSOR;
            let by_ram = processor || chosen && !same_card(&act, device);
            match Self::try_init(&act, (!by_ram).then_some(&manager), processor, w, h, fps, rc, gop_frames, format) {
                Ok((mft, notes, can_force)) => {
                    crate::stamp("encoder opened and set");
                    let api: ICodecAPI = mft.cast()?;
                    let events = if processor { None } else { Some(mft.cast()?) };
                    let room = if processor {
                        let s = MFCreateSample()?;
                        s.AddBuffer(&MFCreateMemoryBuffer(mft.GetOutputStreamInfo(0)?.cbSize)?)?;
                        Some(s)
                    } else {
                        None
                    };
                    let alloc = Self::make_allocator(&manager, w, h, fps)?;
                    crate::stamp("sample pool made");
                    mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                    mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                    return Ok(Encoder {
                        activate: act,
                        mft,
                        api,
                        can_force,
                        events,
                        by_ram,
                        room,
                        alloc,
                        _manager: manager,
                        need_input: 0,
                        pending: 0,
                        last: None,
                        frame_time: 10_000_000 / fps as i64,
                        name,
                        format,
                        notes,
                    });
                }
                Err(e) => {
                    let _ = act.ShutdownObject();
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    unsafe fn try_init(
        act: &IMFActivate,
        manager: Option<&IMFDXGIDeviceManager>,
        processor: bool,
        w: u32,
        h: u32,
        fps: u32,
        rc: RateControl,
        gop_frames: u32,
        format: Format,
    ) -> Result<(IMFTransform, Vec<String>, bool)> {
        let mft: IMFTransform = act.ActivateObject()?;
        crate::stamp("  encoder object made");
        if !processor {
            mft.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        }
        if let Some(m) = manager {
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize)?;
        }
        crate::stamp("  encoder got the GPU");

        let mut notes = Vec::new();
        let api: ICodecAPI = mft.cast()?;
        let can_force = api.IsSupported(&CODECAPI_AVEncVideoForceKeyFrame).is_ok();
        // With keyframes on request, the encoder makes none by itself (only each 10 minutes).
        let gop_frames = if can_force { gop_frames * 300 } else { gop_frames };
        let mut set = |what: &str, id: &GUID, v: VARIANT| {
            if let Err(e) = api.SetValue(id, &v) {
                notes.push(format!("encoder refused {what}: {:#x}", e.code().0));
            }
        };
        let mean_bitrate = match rc {
            RateControl::Quality(q) => {
                set("rate control = quality", &CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32));
                set("quality", &CODECAPI_AVEncCommonQuality, VARIANT::from(q));
                20_000_000
            }
            RateControl::QualityMax(q, peak) => {
                set("rate control = quality", &CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32));
                set("quality", &CODECAPI_AVEncCommonQuality, VARIANT::from(q));
                set("peak bitrate", &CODECAPI_AVEncCommonMaxBitRate, VARIANT::from(peak));
                peak
            }
            RateControl::PeakVbr(mean, peak) => {
                set("rate control = peak VBR", &CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32));
                set("mean bitrate", &CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(mean));
                set("peak bitrate", &CODECAPI_AVEncCommonMaxBitRate, VARIANT::from(peak));
                mean
            }
            RateControl::Vbr(mean) => {
                set("rate control = VBR", &CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32));
                set("mean bitrate", &CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(mean));
                mean
            }
        };
        // Low latency: no B-frames, one frame out for each frame in.
        set("low latency", &CODECAPI_AVLowLatencyMode, VARIANT::from(true));
        set("B-frames = 0", &CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
        set("keyframe distance", &CODECAPI_AVEncMPVGOPSize, VARIANT::from(gop_frames));
        crate::stamp("  encoder settings done");

        let out = video_type(&format.id(), w, h, fps)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, mean_bitrate)?;
        // Each with 8 bits and 4:2:0 colours.
        let profile = [eAVEncH264VProfile_High.0, eAVEncH265VProfile_Main_420_8.0, eAVEncAV1VProfile_Main_420_8.0][format as usize];
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
        mft.SetOutputType(0, &out, 0)?;
        crate::stamp("  output type set");
        let inp = video_type(&MFVideoFormat_NV12, w, h, fps)?;
        mft.SetInputType(0, &inp, 0)?;
        Ok((mft, notes, can_force))
    }

    /// A small pool of NV12 GPU textures. The encoder gives each one back after use.
    unsafe fn make_allocator(manager: &IMFDXGIDeviceManager, w: u32, h: u32, fps: u32) -> Result<IMFVideoSampleAllocatorEx> {
        let mut raw = std::ptr::null_mut();
        MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
        let alloc = IMFVideoSampleAllocatorEx::from_raw(raw);
        alloc.SetDirectXManager(manager)?;
        let attrs = mf::attributes(2)?;
        attrs.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)?;
        let t = video_type(&MFVideoFormat_NV12, w, h, fps)?;
        alloc.InitializeSampleAllocatorEx(2, 8, &attrs, &t)?;
        Ok(alloc)
    }

    /// Get a free input frame and its GPU texture.
    pub fn alloc_frame(&mut self, sink: &mut dyn FnMut(&[u8], i64)) -> Result<(IMFSample, ID3D11Texture2D)> {
        unsafe {
            let sample = loop {
                match self.alloc.AllocateSample() {
                    Ok(s) => break s,
                    // All textures are in the encoder. Wait for it.
                    Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => self.pump(true, sink)?,
                    Err(e) => return Err(e),
                }
            };
            let tex = texture(&sample)?;
            Ok((sample, tex))
        }
    }

    /// Give one frame to the encoder. Finished frames go to `sink(data, time)`.
    pub fn encode(&mut self, sample: &IMFSample, index: u64, keyframe: bool, sink: &mut dyn FnMut(&[u8], i64)) -> Result<()> {
        if self.by_ram {
            let sample = unsafe { in_ram(sample)? };
            return self.give(&sample, index, keyframe, sink);
        }
        self.give(sample, index, keyframe, sink)
    }

    fn give(&mut self, sample: &IMFSample, index: u64, keyframe: bool, sink: &mut dyn FnMut(&[u8], i64)) -> Result<()> {
        unsafe {
            if keyframe && self.can_force {
                self.api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))?;
            }
            sample.SetSampleTime(index as i64 * self.frame_time)?;
            sample.SetSampleDuration(self.frame_time)?;
            while self.events.is_some() && self.need_input == 0 {
                self.pump(true, sink)?;
            }
            self.need_input = self.need_input.saturating_sub(1);
            self.mft.ProcessInput(0, sample, 0)?;
            self.pending += 1;
            self.last = Some(sample.clone());
            self.pump(false, sink)
        }
    }

    /// True when all frames came out of the encoder.
    pub fn idle(&self) -> bool {
        self.pending == 0
    }

    /// Encode the newest picture one more time, with the number `index`. The encoder can still have the sample of that
    /// picture, so it gets a new one. Returns false when there is no picture yet.
    pub fn again(&mut self, index: u64, keyframe: bool, sink: &mut dyn FnMut(&[u8], i64)) -> Result<bool> {
        let Some(last) = self.last.clone() else { return Ok(false) };
        let sample = if self.by_ram {
            // Nobody writes into this buffer again, so both samples can use it.
            unsafe {
                let s = MFCreateSample()?;
                s.AddBuffer(&last.GetBufferByIndex(0)?)?;
                s
            }
        } else {
            let (s, tex) = self.alloc_frame(sink)?;
            unsafe { tex.GetDevice()?.GetImmediateContext()?.CopyResource(&tex, &texture(&last)?) };
            s
        };
        self.give(&sample, index, keyframe, sink)?;
        Ok(true)
    }

    /// Encode the newest picture one more time, as a keyframe with the number `index`.
    /// Only when the encoder is idle. Returns false when that is not possible.
    pub fn keyframe_again(&mut self, index: u64, sink: &mut dyn FnMut(&[u8], i64)) -> Result<bool> {
        if !self.can_force || self.pending != 0 {
            return Ok(false);
        }
        let Some(sample) = self.last.clone() else { return Ok(false) };
        self.give(&sample, index, true, sink)?;
        Ok(true)
    }

    /// Take finished frames out of the encoder. Never waits.
    pub fn poll(&mut self, sink: &mut dyn FnMut(&[u8], i64)) -> Result<()> {
        unsafe { self.pump(false, sink) }
    }

    /// Handle encoder events. With `wait`, block until one event comes.
    unsafe fn pump(&mut self, wait: bool, sink: &mut dyn FnMut(&[u8], i64)) -> Result<()> {
        let Some(events) = self.events.clone() else {
            while self.pending > 0 && self.output(sink)? {}
            return Ok(());
        };
        let mut wait = wait;
        loop {
            let flags = if wait { MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0) } else { MF_EVENT_FLAG_NO_WAIT };
            let ev = match events.GetEvent(flags) {
                Ok(ev) => ev,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e),
            };
            wait = false;
            let ty = ev.GetType()?;
            if ty == METransformNeedInput.0 as u32 {
                self.need_input += 1;
            } else if ty == METransformHaveOutput.0 as u32 {
                self.output(sink)?;
            }
        }
    }

    /// False: there is no more frame now.
    unsafe fn output(&mut self, sink: &mut dyn FnMut(&[u8], i64)) -> Result<bool> {
        let mut out = [MFT_OUTPUT_DATA_BUFFER { pSample: std::mem::ManuallyDrop::new(self.room.clone()), ..Default::default() }];
        let mut status = 0;
        let r = self.mft.ProcessOutput(0, &mut out, &mut status);
        let sample = std::mem::ManuallyDrop::take(&mut out[0].pSample);
        let _ = std::mem::ManuallyDrop::take(&mut out[0].pEvents);
        match r {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let t = self.mft.GetOutputAvailableType(0, 0)?;
                return self.mft.SetOutputType(0, &t, 0).map(|_| true);
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
            Err(e) => return Err(e),
        }
        if let Some(sample) = sample {
            self.pending = self.pending.saturating_sub(1);
            let time = sample.GetSampleTime().unwrap_or(0);
            let processor = self.room.is_some();
            mf::data(&sample, &mut |b| match if processor { crate::h264::frame_with_colours(b) } else { None } {
                Some(b) => sink(&b, time),
                None => sink(b, time),
            })?;
        }
        Ok(true)
    }
}

/// The GPU texture of a sample of the pool.
unsafe fn texture(sample: &IMFSample) -> Result<ID3D11Texture2D> {
    let buf: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
    let mut raw = std::ptr::null_mut();
    buf.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
    Ok(ID3D11Texture2D::from_raw(raw))
}

/// A copy of the picture in RAM. This waits until the graphics card has drawn it.
unsafe fn in_ram(sample: &IMFSample) -> Result<IMFSample> {
    let from: IMF2DBuffer = sample.GetBufferByIndex(0)?.cast()?;
    let len = from.GetContiguousLength()?;
    let to = MFCreateMemoryBuffer(len)?;
    to.SetCurrentLength(len)?;
    let mut done = Ok(());
    mf::bytes(&to, &mut |b| done = from.ContiguousCopyTo(b))?;
    done?;
    let s = MFCreateSample()?;
    s.AddBuffer(&to)?;
    Ok(s)
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.alloc.UninitializeSampleAllocator();
            let _ = MFShutdownObject(&self.mft);
            let _ = self.activate.ShutdownObject();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    /// All encoders count as parts of another graphics card.
    pub static ELSEWHERE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    unsafe fn card() -> (ID3D11Device, ID3D11DeviceContext) {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
        let (mut device, mut ctx) = (None, None);
        let how = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS;
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, None, how, Some(&[D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx)).unwrap();
        let (device, ctx) = (device.unwrap(), ctx.unwrap());
        let _ = device.cast::<ID3D11Multithread>().unwrap().SetMultithreadProtected(true);
        (device, ctx)
    }

    /// Each encoder of this PC with 3 s of moving pictures, 1 s of a still one, a keyframe on request, and 1 s without a pause
    /// in which each picture comes three times. No screen is read. The frames go to `openclip-encoders` in the temporary folder, for a check with another program.
    #[test]
    #[ignore]
    fn all_choices() {
        const W: usize = 1920;
        const H: usize = 1080;
        let (device, ctx) = unsafe { card() };
        let folder = std::env::temp_dir().join("openclip-encoders");
        std::fs::create_dir_all(&folder).unwrap();
        // A tall picture with detail. It moves up.
        let mut x = 1u32;
        let tall: Vec<u8> = (0..W * (H * 2))
            .map(|i| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (60 + (i % W / 16 + i / W / 9) % 120) as u8 + (x >> 28) as u8
            })
            .collect();
        let found = names();
        println!("{found:?}");
        assert!(found[0].0.iter().any(|n| n == PROCESSOR));
        // `OPENCLIP_TEST_FORMAT`: only this one.
        let only: Option<u32> = std::env::var("OPENCLIP_TEST_FORMAT").ok().map(|n| n.parse().unwrap());
        let mut runs: Vec<(Format, String, bool)> = vec![];
        let plays = found.each_ref().map(|f| f.1);
        // The first row of picture `n`.
        let row = |n: u64| if n < 243 { (n.min(180) as usize * 6) % H } else { 150 + n as usize / 3 % 3 * 300 };
        let picture = |n: u64| {
            let mut pic = tall[row(n) * W..(row(n) + H) * W].to_vec();
            pic.extend((0..W * H / 2).map(|i| 110 + (i / W / 30) as u8));
            pic
        };
        let quick = [243, 246, 249].map(picture);
        for (i, (l, _)) in found.into_iter().enumerate().filter(|f| only.map_or(true, |n| n == f.0 as u32)) {
            let f = Format::of(i as u32);
            runs.extend([(f, String::new(), false), (f, "Not there".into(), false)]);
            for n in l {
                runs.extend((n != PROCESSOR).then(|| (f, n.clone(), true)));
                runs.push((f, n, false));
            }
        }
        for (format, want, elsewhere) in runs {
            ELSEWHERE.store(elsewhere, std::sync::atomic::Ordering::Relaxed);
            let mut enc = Encoder::new(&device, W as u32, H as u32, 60, RateControl::PeakVbr(12_000_000, 18_000_000), 120, format, &want).unwrap();
            assert!(enc.format == format, "{:?}", enc.notes);
            assert_eq!(enc.by_ram, elsewhere || want == PROCESSOR);
            assert!(want.is_empty() || (enc.name == want) != (want == "Not there"));
            let (mut raw, mut times, mut keys, mut sps, mut pps, mut vps, mut frames) = (vec![], vec![], vec![], vec![], vec![], vec![], vec![]);
            let mut sink = |d: &[u8], t: i64| {
                let mut out = vec![];
                let key = crate::codec::frame(format, d, &mut out, &mut sps, &mut pps, &mut vps);
                if key {
                    keys.push(times.len());
                }
                assert!(crate::codec::whole(&sps, &out));
                frames.push(crate::mp4::Frame { data: out.into(), key, index: frames.len() as u64 });
                raw.extend_from_slice(d);
                times.push((t + enc_time() / 2) / enc_time());
            };
            let cpu = || unsafe {
                let mut t = [windows::Win32::Foundation::FILETIME::default(); 4];
                let [a, b, c, d] = &mut t;
                windows::Win32::System::Threading::GetProcessTimes(windows::Win32::System::Threading::GetCurrentProcess(), a, b, c, d).unwrap();
                (t[2].dwLowDateTime + t[3].dwLowDateTime) as f64 / 1e4
            };
            let draw = |enc: &mut Encoder, pic: &[u8], n: u64, sink: &mut dyn FnMut(&[u8], i64)| unsafe {
                let (sample, tex) = enc.alloc_frame(sink).unwrap();
                ctx.UpdateSubresource(&tex, 0, None, pic.as_ptr() as *const _, W as u32, 0);
                enc.encode(&sample, n, n % 120 == 0, sink).unwrap();
            };
            // Nothing to give again.
            assert!(!enc.again(0, true, &mut sink).unwrap());
            let (start, before) = (std::time::Instant::now(), cpu());
            let (mut sum, mut max, mut late) = (0.0, 0f64, 0);
            for n in 0..240u64 {
                std::thread::sleep(std::time::Duration::from_micros(n * 16_667).saturating_sub(start.elapsed()));
                let pic = picture(n);
                let t = std::time::Instant::now();
                if n > 180 {
                    assert!(enc.again(n, false, &mut sink).unwrap());
                } else {
                    draw(&mut enc, &pic, n, &mut sink);
                }
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                (sum, max, late) = (sum + ms, max.max(ms), late + (ms > 16.6) as u32);
            }
            let used = (cpu() - before) / start.elapsed().as_secs_f64() / 10.0;
            let t = std::time::Instant::now();
            while !enc.idle() && t.elapsed().as_secs() < 2 {
                std::thread::sleep(std::time::Duration::from_millis(2));
                enc.poll(&mut sink).unwrap();
            }
            assert!(enc.idle() && enc.keyframe_again(240, &mut sink).unwrap());
            let mut inside = 0;
            for n in 241..301u64 {
                inside = inside.max(enc.pending);
                if n % 3 == 0 {
                    draw(&mut enc, &quick[n as usize / 3 % 3], n, &mut sink);
                } else {
                    assert!(enc.again(n, n == 271, &mut sink).unwrap());
                }
            }
            while !enc.idle() && t.elapsed().as_secs() < 4 {
                std::thread::sleep(std::time::Duration::from_millis(2));
                enc.poll(&mut sink).unwrap();
            }
            println!(
                "{format:?} '{want}' elsewhere {elsewhere}: {} {:?}, {} frames, at most {inside} at the same time, keys {keys:?}, {:.1} Mbit/s, call mean {:.2} max {max:.1} ms, over a frame {late}, CPU {used:.0} % of a core with the test, repeat frames {}",
                enc.name, enc.notes, times.len(), raw.len() as f64 * 8.0 / 5.0 / 1e6, sum / 240.0, crate::h264::StreamInfo::parse(&sps, &pps).is_ok()
            );
            let name = format!("{format:?}-{}-{elsewhere}", if want.is_empty() { "automatic" } else { &want });
            std::fs::write(folder.join(format!("{name}.raw")), &raw).unwrap();
            println!("  sps {sps:02x?}\n  pps {pps:02x?}\n  vps {vps:02x?}");
            let file = folder.join(format!("{name}.mp4"));
            let _ = std::fs::remove_file(&file);
            let v = crate::mp4::VideoInfo { width: W as u32, height: H as u32, fps: 60, sps: &sps, pps: &pps, pps2: (!vps.is_empty()).then_some(&vps) };
            crate::mp4::write(&file, &v, &frames, &[]).unwrap();
            assert!(times.iter().copied().eq(0..301), "{times:?}");
            assert_eq!(keys, [0, 120, 240, 271]);
            if plays[format as usize] {
                let off = unsafe { differences(&file, &|n| &tall[row(n) * W..(row(n) + H) * W]) };
                println!("  mean difference of the pictures: first {:.1}, moving {:.1}, still {:.1}, three times each {:.1}", off[0], most(&off[..181]), most(&off[181..243]), most(&off[243..]));
                // Two different ones of the last pictures have a difference of more than 30.
                assert!(off.len() == 301 && most(&off[181..]) < 12.0, "{off:?}");
            }
        }
        ELSEWHERE.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    fn most(v: &[f64]) -> f64 {
        v.iter().copied().fold(0.0, f64::max)
    }

    /// Decode a file. For each picture: how far its brightness is from the right one, as the mean of its pixels.
    unsafe fn differences<'a>(file: &std::path::Path, right: &dyn Fn(u64) -> &'a [u8]) -> Vec<f64> {
        let rd = mf::pictures(file, None).unwrap();
        rd.SetCurrentMediaType(mf::VIDEO, None, &mf::media_type(&MFMediaType_Video, &MFVideoFormat_NV12).unwrap()).unwrap();
        let mut v = vec![];
        loop {
            let r = mf::read(&rd, mf::VIDEO).unwrap();
            if let Some(s) = &r.sample {
                let right = right(v.len() as u64);
                mf::data(s, &mut |d| {
                    let sum: u64 = d.iter().zip(right).step_by(7).map(|(a, b)| a.abs_diff(*b) as u64).sum();
                    v.push(sum as f64 / (right.len() / 7) as f64);
                })
                .unwrap();
            }
            if r.end() {
                return v;
            }
        }
    }

    fn enc_time() -> i64 {
        10_000_000 / 60
    }

    /// Measurement: the cost of each call for one frame, at 60 fps with changing pictures. No screen is read.
    #[test]
    #[ignore]
    fn call_costs() {
        unsafe {
            let (device, ctx) = card();
            let mut enc = Encoder::new(&device, 1920, 1080, 60, RateControl::PeakVbr(12_200_000, 18_300_000), 120, Format::H264, "").unwrap();
            let names = ["wait", "AllocateSample", "texture of the sample", "clear (stands for convert)", "times", "event before", "ProcessInput", "keep sample", "event after", "ProcessOutput", "buffer, lock", "end"];
            let mut sums = [0u64; 12];
            let mut last = 0u64;
            let mut cyc = || {
                let mut c = 0u64;
                crate::recorder::QueryThreadCycleTime(windows::Win32::System::Threading::GetCurrentThread(), &mut c);
                c - std::mem::replace(&mut last, c)
            };
            let (mut outs, mut empty, mut frames) = (0u32, 0u32, 0u32);
            let t = std::time::Instant::now();
            for n in 0..720u64 {
                if n == 120 {
                    (sums, outs, empty, frames) = ([0; 12], 0, 0, 0);
                }
                frames += 1;
                let due = std::time::Duration::from_micros(n * 16_667);
                std::thread::sleep(due.saturating_sub(t.elapsed()));
                sums[0] += cyc();
                let Ok(sample) = enc.alloc.AllocateSample() else { continue };
                sums[1] += cyc();
                let buf: IMFDXGIBuffer = sample.GetBufferByIndex(0).unwrap().cast().unwrap();
                let mut raw = std::ptr::null_mut();
                buf.GetResource(&ID3D11Texture2D::IID, &mut raw).unwrap();
                let tex = ID3D11Texture2D::from_raw(raw);
                sums[2] += cyc();
                let vd = D3D11_RENDER_TARGET_VIEW_DESC {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8_UNORM,
                    ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                let mut v = None;
                device.CreateRenderTargetView(&tex, Some(&vd), Some(&mut v)).unwrap();
                ctx.ClearRenderTargetView(&v.unwrap(), &[(n % 100) as f32 / 100.0, 0.0, 0.0, 0.0]);
                sums[3] += cyc();
                sample.SetSampleTime(n as i64 * enc.frame_time).unwrap();
                sample.SetSampleDuration(enc.frame_time).unwrap();
                sums[4] += cyc();
                while enc.need_input == 0 {
                    let ev = enc.events.as_ref().unwrap().GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)).unwrap();
                    if ev.GetType().unwrap() == METransformNeedInput.0 as u32 {
                        enc.need_input += 1;
                    } else {
                        enc.output(&mut |_, _| {}).unwrap();
                    }
                }
                enc.need_input -= 1;
                sums[5] += cyc();
                enc.mft.ProcessInput(0, &sample, 0).unwrap();
                sums[6] += cyc();
                enc.last = Some(sample.clone());
                sums[7] += cyc();
                loop {
                    let ev = enc.events.as_ref().unwrap().GetEvent(MF_EVENT_FLAG_NO_WAIT);
                    let ty = ev.map(|e| e.GetType().unwrap());
                    sums[8] += cyc();
                    match ty {
                        Err(_) => {
                            empty += 1;
                            break;
                        }
                        Ok(t) if t == METransformNeedInput.0 as u32 => enc.need_input += 1,
                        Ok(_) => {
                            let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
                            let mut status = 0;
                            let r = enc.mft.ProcessOutput(0, &mut out, &mut status);
                            let s = std::mem::ManuallyDrop::take(&mut out[0].pSample);
                            sums[9] += cyc();
                            if r.is_err() {
                                let t = enc.mft.GetOutputAvailableType(0, 0).unwrap();
                                enc.mft.SetOutputType(0, &t, 0).unwrap();
                            }
                            if let Some(s) = s {
                                outs += 1;
                                let b = s.ConvertToContiguousBuffer().unwrap();
                                let (mut p, mut len) = (std::ptr::null_mut(), 0);
                                b.Lock(&mut p, None, Some(&mut len)).unwrap();
                                b.Unlock().unwrap();
                            }
                            sums[10] += cyc();
                        }
                    }
                }
                drop(sample);
                sums[11] += cyc();
            }
            println!("{frames} frames, {outs} came out, {empty} empty events. Thousand cycles per frame:");
            for (n, s) in names.iter().zip(sums) {
                println!("  {n}: {:.0}", s as f64 / frames as f64 / 1000.0);
            }
        }
    }
}
