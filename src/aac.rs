//! The AAC encoder of Windows, and a check of what it gives.
//!
//! The encoder has a fault: some frames play up to a thousand times too loud, for 20 to 40 ms. It happens where a high,
//! clean tone starts or stops. So each frame that can be wrong is decoded once, and a wrong one is encoded again.

use crate::audio::{AAC_BITRATE, FRAME, RATE, SILENT_FRAME};
use crate::mf;
use std::mem::ManuallyDrop;
use windows::core::{Result, GUID};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

const ENCODER: GUID = GUID::from_u128(0x93AF0C51_2275_45d2_A35B_F2BA21CAED00);
const DECODER: GUID = GUID::from_u128(0x32D186A7_218F_4C75_8876_DD77273A8999);

/// The encoder or the decoder, with one input and one output sample that are used again for each frame.
struct Step {
    mft: IMFTransform,
    time: i64,
    in_buf: IMFMediaBuffer,
    in_sample: IMFSample,
    out_buf: IMFMediaBuffer,
    out_sample: IMFSample,
}

unsafe fn sample(size: u32) -> Result<(IMFMediaBuffer, IMFSample)> {
    let b = MFCreateMemoryBuffer(size)?;
    let s = MFCreateSample()?;
    s.AddBuffer(&b)?;
    Ok((b, s))
}

/// 48 kHz, stereo.
unsafe fn kind(sub: &GUID, bytes: u32) -> Result<IMFMediaType> {
    let t = mf::media_type(&MFMediaType_Audio, sub)?;
    t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE as u32)?;
    t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
    t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes)?;
    Ok(t)
}

/// AAC-LC in raw frames.
unsafe fn aac(bitrate: u32) -> Result<IMFMediaType> {
    let t = kind(&MFAudioFormat_AAC, bitrate / 8)?;
    t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
    t.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
    Ok(t)
}

impl Step {
    unsafe fn new(class: &GUID, from: &IMFMediaType, to: Option<IMFMediaType>) -> Result<Self> {
        let mft: IMFTransform = CoCreateInstance(class, None, CLSCTX_INPROC_SERVER)?;
        mft.SetInputType(0, from, 0)?;
        let to = to.map_or_else(|| mft.GetOutputAvailableType(0, 0), Ok)?;
        mft.SetOutputType(0, &to, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        let (in_buf, in_sample) = sample(FRAME as u32 * 4)?;
        let (out_buf, out_sample) = sample(mft.GetOutputStreamInfo(0)?.cbSize.max(FRAME as u32 * 8))?;
        Ok(Step { mft, time: 0, in_buf, in_sample, out_buf, out_sample })
    }

    unsafe fn encoder(bitrate: u32) -> Result<Self> {
        let from = kind(&MFAudioFormat_PCM, RATE as u32 * 4)?;
        from.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
        Self::new(&ENCODER, &from, Some(aac(bitrate)?))
    }

    unsafe fn decoder() -> Result<Self> {
        let from = aac(AAC_BITRATE)?;
        // The end of HEAACWAVEINFO, then the same two bytes as in the MP4 index.
        from.SetBlob(&MF_MT_USER_DATA, &[0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90])?;
        Self::new(&DECODER, &from, None)
    }

    /// One frame in. All that is ready goes to `sink`.
    unsafe fn give(&mut self, data: &[u8], sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        self.in_buf.SetCurrentLength(data.len() as u32)?;
        mf::bytes(&self.in_buf, &mut |b| b.copy_from_slice(data))?;
        let dur = FRAME * 10_000_000 / RATE;
        self.in_sample.SetSampleTime(self.time)?;
        self.in_sample.SetSampleDuration(dur)?;
        self.time += dur;
        self.mft.ProcessInput(0, &self.in_sample, 0)?;
        loop {
            self.out_buf.SetCurrentLength(0)?;
            let mut out = [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(Some(self.out_sample.clone())), ..Default::default() }];
            let r = self.mft.ProcessOutput(0, &mut out, &mut 0);
            let _ = ManuallyDrop::take(&mut out[0].pSample);
            let _ = ManuallyDrop::take(&mut out[0].pEvents);
            match r {
                Ok(()) => mf::bytes(&self.out_buf, &mut |b| {
                    if !b.is_empty() {
                        sink(b)
                    }
                })?,
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    /// The loudest value that this frame gives, alone between silent ones. The decoder is one frame late, so two of them
    /// follow. Its first output type has numbers with a point, so a value above 1 stays visible.
    unsafe fn peak(&mut self, frame: &[u8]) -> Result<f32> {
        let mut p = 0f32;
        for f in [frame, &SILENT_FRAME, &SILENT_FRAME] {
            self.give(f, &mut |b| p = b.chunks_exact(4).fold(p, |p, x| p.max(f32::from_le_bytes([x[0], x[1], x[2], x[3]]).abs())))?;
        }
        Ok(p)
    }
}

/// Frame i of the encoder comes with block i + 2, and it holds the sound of blocks i and i + 1.
const KEPT: usize = 6;
const OWN: std::ops::Range<usize> = KEPT - 3..KEPT - 1;
type Block = [i16; FRAME as usize * 2];

pub struct Aac {
    bitrate: u32,
    coder: Step,
    /// None: this Windows has no decoder.
    ear: Option<Step>,
    /// The last blocks, the newest one at the end.
    last: [Block; KEPT],
    frame: Vec<u8>,
    #[cfg(test)]
    pub fixed: Vec<u32>,
}

impl Aac {
    /// The encoder of Windows knows 96, 128, 160 and 192 kbit/s.
    pub fn new(bitrate: u32) -> Result<Self> {
        unsafe {
            Ok(Aac {
                bitrate,
                coder: Step::encoder(bitrate)?,
                ear: Step::decoder().ok(),
                last: [[0; 2048]; KEPT],
                frame: vec![],
                #[cfg(test)]
                fixed: vec![],
            })
        }
    }

    /// Encode one block of 1024 stereo samples. Each finished AAC frame goes to `sink`.
    pub fn encode(&mut self, pcm: &[i16], sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        self.last.rotate_left(1);
        self.last[KEPT - 1].copy_from_slice(pcm);
        unsafe {
            self.frame.clear();
            self.coder.give(raw(&self.last[KEPT - 1]), &mut |f| self.frame.extend_from_slice(f))?;
            if self.frame.is_empty() {
                return Ok(());
            }
            if !self.good() {
                self.again()?;
            }
        }
        sink(&self.frame);
        Ok(())
    }

    /// Is the frame as loud as its sound? The parts of a good one are at most 2 times as loud, alone.
    unsafe fn good(&mut self) -> bool {
        // Frames of eight short windows are always right.
        if self.frame[1] >> 5 & 3 == 2 || self.bitrate == AAC_BITRATE && self.usual() {
            return true;
        }
        let Some(ear) = self.ear.as_mut() else { return true };
        // Next to a loud sound, a soft rest in the silence is normal.
        let most = (2.0 * peak(&self.last[OWN])).max(0.02 * peak(&self.last)).max(0.002);
        ear.peak(&self.frame).map_or(true, |p| p <= most)
    }

    /// Only for the bitrate of the recorder: a frame of usual size in an even sound needs no check. This saves most of
    /// the work with the sound of a game. In a test, 1 of 4008 wrong frames was like this. At 96 kbit/s there are more.
    fn usual(&self) -> bool {
        let part = self.frame.len() as f32 * 8.0 * RATE as f32 / (self.bitrate as f32 * FRAME as f32);
        let near = [4, 3, 2, 1].map(|n| peak(&self.last[KEPT - n..][..1]) + 0.0001);
        let (low, high) = near.iter().fold((1.0f32, 0.0f32), |(l, h), x| (l.min(*x), h.max(*x)));
        (0.5..=1.0).contains(&part) && high <= low * 1.3
    }

    /// A new encoder gets the last blocks with a little noise, and goes on from here.
    unsafe fn again(&mut self) -> Result<()> {
        let mut seed = 1u32;
        for n in 1..=8 {
            let noise = peak(&self.last[OWN]) * 32768.0 * 0.003 * n as f32 + 1.0;
            let mut coder = Step::encoder(self.bitrate)?;
            for mut b in self.last {
                for x in &mut b {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    *x = (*x as f32 + noise * (seed as f32 / (1u32 << 31) as f32 - 1.0)) as i16;
                }
                self.frame.clear();
                coder.give(raw(&b), &mut |f| self.frame.extend_from_slice(f))?;
            }
            if self.good() {
                self.coder = coder;
                #[cfg(test)]
                self.fixed.push(n);
                return Ok(());
            }
        }
        // Better 20 ms of silence than this.
        self.frame.clear();
        self.frame.extend_from_slice(&SILENT_FRAME);
        #[cfg(test)]
        self.fixed.push(9);
        Ok(())
    }
}

fn peak(b: &[Block]) -> f32 {
    b.iter().flatten().fold(0, |p, x| p.max(x.unsigned_abs())) as f32 / 32768.0
}

fn raw(b: &Block) -> &[u8] {
    unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u8, std::mem::size_of::<Block>()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn start() {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
    }

    /// Encodes a file with raw sound: `OPENCLIP_PCM` = in, `OPENCLIP_AAC` = out, `OPENCLIP_RATE` = bit/s.
    #[test]
    #[ignore]
    fn encode_file() {
        let v = |n: &str| std::env::var(n).unwrap();
        for f in v("OPENCLIP_PCM").split(';') {
            let pcm = std::fs::read(f).unwrap();
            unsafe { start() };
            let mut a = Aac::new(v("OPENCLIP_RATE").parse().unwrap()).unwrap();
            let (mut out, mut many) = (vec![], vec![]);
            for b in pcm.chunks_exact(4096) {
                let b: Vec<i16> = b.chunks_exact(2).map(|x| i16::from_le_bytes([x[0], x[1]])).collect();
                let mut n = 0;
                a.encode(&b, &mut |f| {
                    crate::audio::tests::adts(&mut out, f);
                    n += 1;
                })
                .unwrap();
                many.push(n);
            }
            assert!(many[..2] == [0, 0] && many[2..].iter().all(|n| *n == 1), "one frame for each block");
            std::fs::write(format!("{f}.aac"), out).unwrap();
            println!("ENC {f}: {} frames, again {}, by round {:?}", many.len(), a.fixed.len(), [1, 2, 3, 4, 5, 6, 7, 8, 9].map(|n| a.fixed.iter().filter(|x| **x == n).count()));
        }
    }

    /// Tones that start and stop at all places of a frame. Without the check, about 1 of 20 plays much too loud.
    #[test]
    fn no_loud_frames() {
        unsafe {
            start();
            let mut a = Aac::new(AAC_BITRATE).unwrap();
            let mut ear = Step::decoder().unwrap();
            let mut top = 0f32;
            for i in 0..1200usize {
                let mut b = [0i16; 2048];
                for (k, x) in b.iter_mut().enumerate() {
                    let at = i * 1024 + k / 2;
                    if at % 6151 < 3000 {
                        *x = ((at % 6151) as f32 * (0.4 + (at / 6151) as f32 * 0.0093)).sin().mul_add(400.0, 0.0) as i16;
                    }
                }
                a.encode(&b, &mut |f| top = top.max(ear.peak(f).unwrap())).unwrap();
            }
            // Some versions of Windows have the fault less often, or not at all. So the number is not checked.
            println!("{} frames encoded again, loudest {top}", a.fixed.len());
            assert!(top < 0.03, "loudest {top}, {} frames encoded again", a.fixed.len());
        }
    }
}
