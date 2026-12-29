//! H.264 encode on the GPU with the hardware encoder of Media Foundation.
//! This works with NVIDIA, AMD and Intel GPUs and needs no extra files.

use crate::mf::{self, pack};
use windows::core::{Interface, Result, GUID, PWSTR, VARIANT};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET};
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

pub struct Encoder {
    activate: IMFActivate,
    mft: IMFTransform,
    api: ICodecAPI,
    /// The encoder can make a keyframe on request. Then the recorder decides when keyframes come.
    pub can_force: bool,
    events: IMFMediaEventGenerator,
    alloc: IMFVideoSampleAllocatorEx,
    _manager: IMFDXGIDeviceManager,
    need_input: u32,
    /// Frames that are in the encoder now.
    pending: u32,
    /// The newest input frame. With it the encoder can make a keyframe of a still screen.
    last: Option<IMFSample>,
    frame_time: i64,
    pub name: String,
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
    pub fn new(device: &ID3D11Device, w: u32, h: u32, fps: u32, rc: RateControl, gop_frames: u32) -> Result<Self> {
        unsafe {
            let manager = mf::manager(device)?;

            // List the hardware H.264 encoders. Use the first one that accepts our GPU.
            let out_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
            let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&out_info),
                &mut acts,
                &mut count,
            )?;
            crate::stamp("encoder list read");
            let list: Vec<IMFActivate> =
                std::slice::from_raw_parts_mut(acts, count as usize).iter_mut().filter_map(|a| a.take()).collect();
            CoTaskMemFree(Some(acts as *const _));

            let mut last_err = windows::core::Error::from(MF_E_TOPO_CODEC_NOT_FOUND);
            for act in list {
                let mut name = String::new();
                let mut p = PWSTR::null();
                let mut len = 0;
                if act.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut len).is_ok() {
                    name = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const _));
                }
                match Self::try_init(&act, &manager, w, h, fps, rc, gop_frames) {
                    Ok((mft, notes, can_force)) => {
        crate::stamp("encoder opened and set");
                        let events: IMFMediaEventGenerator = mft.cast()?;
                        let api: ICodecAPI = mft.cast()?;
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
                            alloc,
                            _manager: manager,
                            need_input: 0,
                            pending: 0,
                            last: None,
                            frame_time: 10_000_000 / fps as i64,
                            name,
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
    }

    unsafe fn try_init(
        act: &IMFActivate,
        manager: &IMFDXGIDeviceManager,
        w: u32,
        h: u32,
        fps: u32,
        rc: RateControl,
        gop_frames: u32,
    ) -> Result<(IMFTransform, Vec<String>, bool)> {
        let mft: IMFTransform = act.ActivateObject()?;
        crate::stamp("  encoder object made");
        let attrs = mft.GetAttributes()?;
        attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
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

        let out = video_type(&MFVideoFormat_H264, w, h, fps)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, mean_bitrate)?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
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
            let buf: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            let mut raw = std::ptr::null_mut();
            buf.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            let tex = ID3D11Texture2D::from_raw(raw);
            Ok((sample, tex))
        }
    }

    /// Give one frame to the encoder. Finished frames go to `sink(data, time)`.
    pub fn encode(&mut self, sample: &IMFSample, index: u64, keyframe: bool, sink: &mut dyn FnMut(&[u8], i64)) -> Result<()> {
        unsafe {
            if keyframe && self.can_force {
                self.api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))?;
            }
            sample.SetSampleTime(index as i64 * self.frame_time)?;
            sample.SetSampleDuration(self.frame_time)?;
            while self.need_input == 0 {
                self.pump(true, sink)?;
            }
            self.need_input -= 1;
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

    /// Encode the newest picture one more time, as a keyframe with the number `index`.
    /// Only when the encoder is idle. Returns false when that is not possible.
    pub fn keyframe_again(&mut self, index: u64, sink: &mut dyn FnMut(&[u8], i64)) -> Result<bool> {
        if !self.can_force || self.pending != 0 {
            return Ok(false);
        }
        let Some(sample) = self.last.clone() else { return Ok(false) };
        self.encode(&sample, index, true, sink)?;
        Ok(true)
    }

    /// Take finished frames out of the encoder. Never waits.
    pub fn poll(&mut self, sink: &mut dyn FnMut(&[u8], i64)) -> Result<()> {
        unsafe { self.pump(false, sink) }
    }

    /// Handle encoder events. With `wait`, block until one event comes.
    unsafe fn pump(&mut self, wait: bool, sink: &mut dyn FnMut(&[u8], i64)) -> Result<()> {
        let mut wait = wait;
        loop {
            let flags = if wait { MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0) } else { MF_EVENT_FLAG_NO_WAIT };
            let ev = match self.events.GetEvent(flags) {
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

    unsafe fn output(&mut self, sink: &mut dyn FnMut(&[u8], i64)) -> Result<()> {
        let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
        let mut status = 0;
        let r = self.mft.ProcessOutput(0, &mut out, &mut status);
        let sample = std::mem::ManuallyDrop::take(&mut out[0].pSample);
        let _ = std::mem::ManuallyDrop::take(&mut out[0].pEvents);
        match r {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let t = self.mft.GetOutputAvailableType(0, 0)?;
                return self.mft.SetOutputType(0, &t, 0);
            }
            Err(e) => return Err(e),
        }
        if let Some(sample) = sample {
            self.pending = self.pending.saturating_sub(1);
            let time = sample.GetSampleTime().unwrap_or(0);
            mf::bytes(&sample.ConvertToContiguousBuffer()?, |b| sink(b, time))?;
        }
        Ok(())
    }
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

    /// Measurement: the cost of each call for one frame, at 60 fps with changing pictures. No screen is read.
    #[test]
    #[ignore]
    fn call_costs() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
            let (mut device, mut ctx) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .unwrap();
            let (device, ctx) = (device.unwrap(), ctx.unwrap());
            let _ = device.cast::<ID3D11Multithread>().unwrap().SetMultithreadProtected(true);
            let mut enc = Encoder::new(&device, 1920, 1080, 60, RateControl::PeakVbr(12_200_000, 18_300_000), 120).unwrap();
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
                    let ev = enc.events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)).unwrap();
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
                    let ev = enc.events.GetEvent(MF_EVENT_FLAG_NO_WAIT);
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
