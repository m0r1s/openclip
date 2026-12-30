//! The steps of Media Foundation that several parts of the program need.

use crate::app::wide_path;
use std::path::Path;
use windows::core::{Result, GUID, PCWSTR, PROPVARIANT};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Media::MediaFoundation::*;

/// The first picture track, and the next sample of any track.
pub const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
pub const ANY: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;

/// Two numbers in one value, as Media Foundation wants sizes and frame rates.
pub fn pack(a: u32, b: u32) -> u64 {
    (a as u64) << 32 | b as u64
}

pub unsafe fn attributes(n: u32) -> Result<IMFAttributes> {
    let mut a = None;
    MFCreateAttributes(&mut a, n)?;
    Ok(a.unwrap())
}

pub unsafe fn media_type(major: &GUID, sub: &GUID) -> Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, major)?;
    t.SetGUID(&MF_MT_SUBTYPE, sub)?;
    Ok(t)
}

pub unsafe fn manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    let (mut token, mut m) = (0, None);
    MFCreateDXGIDeviceManager(&mut token, &mut m)?;
    let m = m.unwrap();
    m.ResetDevice(device, token)?;
    Ok(m)
}

pub unsafe fn reader(path: &Path, how: Option<&IMFAttributes>) -> Result<IMFSourceReader> {
    let t = wide_path(path);
    MFCreateSourceReaderFromURL(PCWSTR(t.as_ptr()), how)
}

/// Read no other track than this one.
pub unsafe fn only(rd: &IMFSourceReader, track: u32) -> Result<()> {
    rd.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    rd.SetStreamSelection(track, true)
}

/// H.264 with 10 bits, 4:2:2 or 4:4:4 colours. Windows has no decoder for it, but does not say so: it waits for ever
/// for the first picture. The file tells the profile, so nobody has to ask the decoder.
pub unsafe fn blocks(rd: &IMFSourceReader) -> bool {
    rd.GetNativeMediaType(VIDEO, 0).and_then(|t| t.GetUINT32(&MF_MT_MPEG2_PROFILE)).is_ok_and(|p| [44, 110, 122, 244].contains(&p))
}

/// A reader that decodes the pictures. An error when Windows cannot do that.
pub unsafe fn pictures(path: &Path, how: Option<&IMFAttributes>) -> Result<IMFSourceReader> {
    let rd = reader(path, how)?;
    only(&rd, VIDEO)?;
    if blocks(&rd) {
        return Err(MF_E_TOPO_CODEC_NOT_FOUND.into());
    }
    Ok(rd)
}

/// Go to a time in 100 ns.
pub unsafe fn seek(rd: &IMFSourceReader, t: i64) -> Result<()> {
    rd.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(t))
}

pub struct Read {
    pub track: u32,
    flags: u32,
    /// In 100 ns.
    pub time: i64,
    /// Some steps give no sample, also before the end.
    pub sample: Option<IMFSample>,
}

impl Read {
    pub fn end(&self) -> bool {
        self.flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0
    }

    pub fn new_type(&self) -> bool {
        self.flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0
    }
}

pub unsafe fn read(rd: &IMFSourceReader, track: u32) -> Result<Read> {
    let mut r = Read { track: 0, flags: 0, time: 0, sample: None };
    rd.ReadSample(track, 0, Some(&mut r.track), Some(&mut r.flags), Some(&mut r.time), Some(&mut r.sample))?;
    Ok(r)
}

/// Read until the first sample. None: the track ends before it.
pub unsafe fn first(rd: &IMFSourceReader, track: u32) -> Result<Option<i64>> {
    loop {
        let r = read(rd, track)?;
        if r.sample.is_some() || r.end() {
            return Ok(r.sample.map(|_| r.time));
        }
    }
}

/// The data of a buffer.
pub unsafe fn bytes(b: &IMFMediaBuffer, f: &mut dyn FnMut(&mut [u8])) -> Result<()> {
    let (mut p, mut len) = (std::ptr::null_mut(), 0);
    b.Lock(&mut p, None, Some(&mut len))?;
    f(std::slice::from_raw_parts_mut(p, len as usize));
    let _ = b.Unlock();
    Ok(())
}

/// The data of a sample.
pub unsafe fn data(s: &IMFSample, f: &mut dyn FnMut(&mut [u8])) -> Result<()> {
    bytes(&s.ConvertToContiguousBuffer()?, f)
}
