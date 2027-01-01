//! The AAC encoder of Windows, and a check of what it gives.
//!
//! The encoder has a fault: some frames play up to a thousand times too loud, for 20 to 40 ms. It happens where a high,
//! clean tone starts or stops. So each frame that can be wrong is decoded once, and a wrong one is encoded again.

use crate::audio::{AAC_BITRATE, FRAME, RATE, SILENT_FRAME};
use crate::mf;
use std::collections::VecDeque;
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
/// After this many blocks, an encoder nearly always picks the same windows as one that got every block.
pub const HISTORY: usize = 32;
type Block = [i16; FRAME as usize * 2];

pub struct Aac {
    bitrate: u32,
    coder: Step,
    /// None: this Windows has no decoder.
    ear: Option<Step>,
    /// The last blocks, the newest one at the end.
    last: [Block; KEPT],
    /// The mean energy of these blocks, left and right.
    energy: [[f32; 2]; KEPT],
    /// The latest blocks that the encoder did not get.
    missed: VecDeque<Block>,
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
                energy: [[0.0; 2]; KEPT],
                missed: VecDeque::new(),
                frame: vec![],
                #[cfg(test)]
                fixed: vec![],
            })
        }
    }

    /// Leave this block out of the encoder, because another encoder makes its frame.
    pub fn skip(&mut self, pcm: &[i16]) {
        self.keep(pcm);
        if self.missed.len() == HISTORY {
            self.missed.pop_front();
        }
        self.missed.push_back(self.last[KEPT - 1]);
    }

    /// Use this encoder again after some blocks were left out. `like` is the frame that the other encoder just made. It
    /// holds only sound that both have, so it is used if our next frame can follow it. If not, the other encoder is
    /// getting ready for a sound that only it has, and our own frame is used.
    pub fn catch_up(&mut self, pcm: &[i16], like: &[u8]) -> Result<&[u8]> {
        self.keep(pcm);
        self.frame.clear();
        unsafe {
            for b in self.missed.drain(..) {
                self.coder.give(raw(&b), &mut |_| ())?;
            }
            self.coder.give(raw(&self.last[KEPT - 1]), &mut |f| self.frame.extend_from_slice(f))?;
            if same_end(like, &self.frame) {
                self.frame.clear();
                self.frame.extend_from_slice(like);
            } else if !self.good() {
                self.again()?;
            }
        }
        Ok(&self.frame)
    }

    fn keep(&mut self, pcm: &[i16]) {
        self.last.rotate_left(1);
        self.last[KEPT - 1].copy_from_slice(pcm);
        self.energy.rotate_left(1);
        let sum = pcm.chunks_exact(2).fold([0i64; 2], |s, x| [s[0] + (x[0] as i32 * x[0] as i32) as i64, s[1] + (x[1] as i32 * x[1] as i32) as i64]);
        self.energy[KEPT - 1] = sum.map(|s| s as f32 / FRAME as f32);
    }

    /// Encode one block of 1024 stereo samples. Each finished AAC frame goes to `sink`.
    pub fn encode(&mut self, pcm: &[i16], sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        self.keep(pcm);
        unsafe {
            // Only after a pause. In all other cases, `catch_up` did this already.
            for b in self.missed.drain(..) {
                self.coder.give(raw(&b), &mut |_| ())?;
            }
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
        if window(&self.frame).is_some_and(|w| w.0 == 2) || self.bitrate == AAC_BITRATE && self.usual() {
            return true;
        }
        let Some(ear) = self.ear.as_mut() else { return true };
        // Next to a loud sound, a soft rest in the silence is normal.
        let most = (2.0 * peak(&self.last[OWN])).max(0.02 * peak(&self.last)).max(0.002);
        ear.peak(&self.frame).map_or(true, |p| p <= most)
    }

    /// Only for the bitrate of the recorder: a frame of usual size in an even sound needs no check. With game sound,
    /// this skips about a third of the checks. In a test, 2 of 5589 wrong frames got through. "Even" is about the energy,
    /// because the loudest sample jumps too much in noise. At 96 kbit/s more wrong frames would get through.
    fn usual(&self) -> bool {
        let part = self.frame.len() as f32 * 8.0 * RATE as f32 / (self.bitrate as f32 * FRAME as f32);
        let even = |side: usize| {
            let (low, high) = self.energy[KEPT - 4..].iter().map(|e| e[side] + 1.0).fold((f32::MAX, 0.0f32), |(l, h), x| (l.min(x), h.max(x)));
            high <= low * 6.0
        };
        (0.5..=1.0).contains(&part) && even(0) && even(1)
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

/// The window of a frame, and its shape. None when the left and the right side have different ones: then they are not at a
/// fixed place in the frame. The encoder of Windows 10 never does that, but others can.
fn window(f: &[u8]) -> Option<(u8, u8)> {
    // Three bits for the type (1 = a pair of channels), four for its number, one for a common window.
    (f.len() > 1 && f[0] & 0xe1 == 0x21).then(|| (f[1] >> 5 & 3, f[1] >> 4 & 1))
}

/// Do the windows of both frames end the same way? The next frame overlaps with the end, so it then fits after both.
/// Long and stop windows (0, 3) end long, start and short windows (1, 2) end short.
pub fn same_end(a: &[u8], b: &[u8]) -> bool {
    let end = |f: &[u8]| window(f).map(|w| (matches!(w.0, 1 | 2), w.1));
    end(a).is_some() && end(a) == end(b)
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

    /// A part takes the frames of the mix while both have the same sound. The switch must not be audible: the decoded
    /// part has to be as close to its sound as one that always had its own encoder.
    /// `OPENCLIP_PCM` = a file with raw sound to use here.
    #[test]
    fn a_part_takes_the_frames_of_the_mix() {
        use crate::audio::Coder;
        const N: usize = 4000;
        let mut s = 7u32;
        let mut rnd = move || {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            (s >> 8) as f32 / (1u32 << 24) as f32
        };
        // Tones and noise, a hit now and then, and a pause.
        let mut hit = 0f32;
        let mut game: Vec<i16> = (0..N * 1024).flat_map(|k| {
            let t = k as f32 / 48000.0;
            hit = if rnd() < 0.00005 { 1.0 } else { hit * 0.9995 };
            let on = if (k / 1024) % 900 > 850 { 0.0 } else { 1.0 };
            let x = on * ((t * 1400.0).sin() * 2500.0 + (t * 5000.0).sin() * 900.0 * (t * 3.0).sin() + (rnd() - 0.5) * (300.0 + 14000.0 * hit));
            [x as i16, (x * 0.7) as i16]
        }).collect();
        if let Ok(f) = std::env::var("OPENCLIP_PCM") {
            let v: Vec<i16> = std::fs::read(f).unwrap().chunks_exact(2).map(|x| i16::from_le_bytes([x[0], x[1]])).collect();
            game = v.into_iter().cycle().take(N * 2048).collect();
        }
        unsafe { start() };
        let (mut mix, mut part, mut own) = (Coder::new().unwrap(), Coder::new_quiet().unwrap(), Coder::new_quiet().unwrap());
        let (mut parts, mut owns) = (vec![], vec![]);
        // The other sound comes and goes: every 5 to 125 blocks, at any place in a block.
        let (mut next, mut other, mut changes, mut shared) = (20 * 1024, false, 0, 0);
        for i in 0..N {
            let mut g: Vec<i16> = game[i * 2048..][..2048].to_vec();
            // Windows adds different noise to each stream.
            let mut m: Vec<i16> = g.iter().map(|x| if *x == 0 { 0 } else { x.saturating_add((rnd() * 4.99) as i16 - 2) }).collect();
            for k in 0..1024 {
                let at = i * 1024 + k;
                if at >= next {
                    other = !other;
                    changes += 1;
                    next = at + 5 * 1024 + (rnd() * 120.0 * 1024.0) as usize;
                }
                if other {
                    let x = ((at as f32 * 0.05).sin() * 3000.0) as i16;
                    (m[k * 2], m[k * 2 + 1]) = (m[k * 2].saturating_add(x), m[k * 2 + 1].saturating_add(x));
                }
            }
            let sound = |b: &[i16]| b.iter().any(|x| x.unsigned_abs() > 2);
            let (on, loud) = (sound(&g), sound(&m));
            let mut made = None;
            mix.frame(&mut m, loud, &mut |f| made = Some(f)).unwrap();
            own.frame(&mut g.clone(), on, &mut |f| owns.push(f)).unwrap();
            part.part(&mut g, on, &m, made.as_ref(), &mut |f| {
                shared += made.as_ref().is_some_and(|m| std::sync::Arc::ptr_eq(m, &f)) as usize;
                parts.push(f);
            })
            .unwrap();
            assert_eq!(parts.len(), owns.len(), "one frame for each block");
        }
        let decode = |v: &[std::sync::Arc<[u8]>]| unsafe {
            let mut d = Step::decoder().unwrap();
            let mut out: Vec<f32> = vec![];
            v.iter().for_each(|f| d.give(f, &mut |b| out.extend(b.chunks_exact(4).map(|x| f32::from_le_bytes([x[0], x[1], x[2], x[3]]) * 32768.0))).unwrap());
            out
        };
        let (a, b) = (decode(&parts), decode(&owns));
        // How many blocks late the decoded sound is.
        let off = |v: &[f32], by: usize| (200_000..260_000).map(|k| (v[k + by * 2048] - game[k] as f32).powi(2)).sum::<f32>();
        let by = (0..4).min_by(|x, y| off(&b, *x).total_cmp(&off(&b, *y))).unwrap();
        // The energy of the error in every 128 samples.
        let err = |v: &[f32]| v[by * 2048..].chunks_exact(256).zip(game.chunks_exact(256)).map(|(x, g)| x.iter().zip(g).map(|(x, g)| (x - *g as f32).powi(2)).sum::<f32>() / 256.0).collect::<Vec<_>>();
        let (ea, eb) = (err(&a), err(&b));
        // Compared with the largest error nearby, because two encoders do not put their noise in the same place.
        let worst = (0..ea.len()).map(|i| (ea[i] / (eb[i.saturating_sub(24)..(i + 24).min(eb.len())].iter().fold(0f32, |m, x| m.max(*x)) + 4.0), i)).max_by(|x, y| x.0.total_cmp(&y.0)).unwrap();
        let mean = |e: &[f32]| e.iter().sum::<f32>() / e.len() as f32;
        println!("SHARE {changes} changes, {shared} of {N} frames from the mix, place {by}, mean error {} and {}, worst {worst:?}", mean(&ea), mean(&eb));
        // A window that ends short must be before one that starts short (2, 3).
        let wrong = |v: &[std::sync::Arc<[u8]>]| v.windows(2).filter(|w| window(&w[0]).zip(window(&w[1])).is_some_and(|(a, b)| matches!(a.0, 1 | 2) != matches!(b.0, 2 | 3))).count();
        let kinds = |v: &[std::sync::Arc<[u8]>]| (v.iter().filter(|f| window(f).is_none()).count(), [0, 1, 2, 3].map(|k| v.iter().filter(|f| window(f).is_some_and(|w| w.0 == k)).count()), v.iter().filter(|f| window(f).is_some_and(|w| w.1 == 1)).count());
        let facts = format!("do not fit: {} and {}, windows {:?} and {:?}, {shared} from the mix, error {} and {}, worst {worst:?}", wrong(&parts), wrong(&owns), kinds(&parts), kinds(&owns), mean(&ea), mean(&eb));
        println!("{facts}");
        assert!(wrong(&parts) <= wrong(&owns), "{facts}");
        assert!(shared > N / 5 && mean(&ea) < mean(&eb) * 1.1 && worst.0 < 4.0, "{facts}");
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
